//! Validate every relative request before reading a credential. Rebuild URLs on
//! the approved origin, never resolving an untrusted link or following redirects.
use std::{io::Read, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use reqwest::{Method, StatusCode, Url, header};

use super::{Descriptor, Instance, Response, State, watch};
use crate::plugins::Route;

const MAX_REQUEST: usize = 1024 * 1024;
const MAX_RESPONSE: u64 = 8 * 1024 * 1024;

#[derive(Debug)]
pub(super) struct TooLarge;
impl std::fmt::Display for TooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("attachment exceeds configured size limit")
    }
}
impl std::error::Error for TooLarge {}

// Re-enter fetch (including metadata) rather than replaying a stale download.
#[derive(Debug)]
pub(super) struct Conflict(pub Option<u64>);
impl std::fmt::Display for Conflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("document revision conflict")
    }
}
impl std::error::Error for Conflict {}

pub(super) fn check_scope(base: &Url, url: &Url) -> Result<()> {
    let prefix = base.path().trim_end_matches('/');
    ensure!(
        url.origin() == base.origin()
            && url.username().is_empty()
            && url.password().is_none()
            && url
                .path()
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/')),
        "URL outside approved plugin origin or context path"
    );
    Ok(())
}

// The URL parser normalizes dot segments. Validate first, including escaped
// separators, encoded dot segments, control bytes and double escapes.
fn segment(raw: &str) -> Result<String> {
    let mut iter = raw.bytes();
    let mut decoded = Vec::with_capacity(raw.len());
    while let Some(b) = iter.next() {
        let c = if b == b'%' {
            let digit = |n: Option<u8>| {
                n.and_then(|c| (c as char).to_digit(16))
                    .context("invalid plugin URL escape")
            };
            (digit(iter.next())? * 16 + digit(iter.next())?) as u8
        } else {
            b
        };
        decoded.push(c);
    }
    let decoded = String::from_utf8(decoded).context("invalid UTF-8 URL segment")?;
    ensure!(
        !matches!(decoded.trim(), "" | "." | "..")
            && !decoded.contains(['/', '\\', '%', ';', ':'])
            && !decoded.chars().any(char::is_control),
        "unsafe plugin URL segment"
    );
    Ok(decoded)
}

fn matches_path(pattern: &str, path: &[String], item: Option<&Descriptor>) -> bool {
    let mut actual = path.iter();
    for token in pattern.split('/') {
        if token == "**" {
            return true;
        }
        let Some(value) = actual.next() else {
            return false;
        };
        match token {
            "*" => (),
            "{id}" if value.bytes().all(|c| c.is_ascii_digit()) && !value.starts_with('0') => (),
            "{item_id}"
                if item.is_some_and(|i| i.id.rsplit(':').next() == Some(value.as_str())) => {}
            "{parent_id}"
                if item.is_some_and(|i| i.data["parent_id"].as_str() == Some(value.as_str())) => {}
            "{filename}" if item.is_some_and(|i| i.title == *value) => (),
            literal if literal == value && !literal.starts_with('{') => (),
            _ => return false,
        }
    }
    actual.next().is_none()
}

fn field(expected: &str, value: &str, instance: &Instance, item: Option<&Descriptor>) -> bool {
    match expected {
        "{revision}" => item.is_some_and(|i| i.revision == value),
        "{limit}" => value == instance.page_size.to_string(),
        "{offset}" => value.parse::<u32>().is_ok_and(|n| n.to_string() == value),
        "{space}" => instance.spaces.iter().any(|key| key == value),
        template if template.contains("{space}") => instance.spaces.iter().any(|key| {
            let quoted = serde_json::to_string(key).expect("strings serialize");
            template.replace("{space}", &quoted[1..quoted.len() - 1]) == value
        }),
        literal => literal == value,
    }
}

fn authorize<'a>(
    base: &Url,
    routes: &'a [Route],
    method: &str,
    target: &str,
    credential: &str,
    instance: &Instance,
    item: Option<&Descriptor>,
) -> Result<(Url, &'a Route)> {
    ensure!(
        target.len() <= 8192
            && !target.contains(['#', '\\'])
            && !target.chars().any(char::is_control),
        "invalid plugin URL"
    );
    let (path, query) = target
        .split_once('?')
        .map_or((target, None), |(p, q)| (p, Some(q)));
    let segments = path.split('/').map(segment).collect::<Result<Vec<_>>>()?;
    let mut url = base.clone();
    url.path_segments_mut()
        .map_err(|_| anyhow::anyhow!("invalid plugin base URL"))?
        .pop_if_empty()
        .extend(&segments);
    url.set_query(query);
    check_scope(base, &url)?;
    let fields = url.query_pairs().into_owned().collect::<Vec<_>>();
    let route = routes
        .iter()
        .find(|r| {
            r.method == method
                && r.credential.as_deref().unwrap_or_default() == credential
                && (!r.attachment || instance.attachments.enabled)
                && matches_path(&r.path, &segments, item)
                && r.query.as_ref().is_none_or(|policy| {
                    policy.len() == fields.len()
                        && policy.iter().all(|(name, expected)| {
                            fields
                                .iter()
                                .any(|(k, v)| k == name && field(expected, v, instance, item))
                        })
                })
        })
        .context("request denied by plugin manifest or source permissions")?;
    // Send only validated pairs. Different server-side query separator rules
    // must not change the meaning of an approved field.
    if route.query.is_some() && !fields.is_empty() {
        url.query_pairs_mut().clear().extend_pairs(&fields);
    }
    Ok((url, route))
}

pub(super) fn backoff(
    instance: &Instance,
    retries: u32,
    after: Option<u64>,
    exhausted: &str,
) -> Result<()> {
    let policy = &instance.retry;
    if let Some(wait) = after
        && (wait > policy.max_delay_seconds || retries >= policy.max_retries)
    {
        return Err(watch::RetryAfter(wait).into());
    }
    if retries >= policy.max_retries {
        bail!("{exhausted}");
    }
    let secs = policy
        .initial_delay_seconds
        .saturating_mul(1 << retries)
        .min(policy.max_delay_seconds)
        .max(after.unwrap_or_default());
    tracing::warn!(
        retry = retries + 1,
        delay_seconds = secs,
        "retrying source request"
    );
    watch::delay(Duration::from_secs(secs))
}

fn transient(code: StatusCode) -> bool {
    matches!(code.as_u16(), 408 | 429 | 500 | 502 | 503 | 504)
}

pub(super) fn send(
    s: &mut State,
    method: &str,
    path: &str,
    credential: &str,
    body: &[u8],
) -> Result<Response> {
    let instance = &s.approved.instance;
    let (url, route) = authorize(
        &s.base,
        &s.approved.manifest.permissions.http,
        method,
        path,
        credential,
        instance,
        s.current.as_ref(),
    )?;
    let method = match method {
        "GET" => Method::GET,
        "HEAD" => Method::HEAD,
        "POST" => Method::POST,
        _ => bail!("unknown plugin HTTP method"),
    };
    ensure!(
        body.len() <= MAX_REQUEST && (body.is_empty() || method == Method::POST),
        "invalid plugin request body"
    );
    if !credential.is_empty() && !s.keys.contains_key(credential) {
        // Credentials live only for this one approved source refresh. Keep
        // checking grants before every request, including every retry.
        s.keys
            .insert(credential.to_owned(), s.approved.key(credential)?);
    }
    let attachment = s.current.as_ref().is_some_and(|i| i.format != "text")
        && route.attachment
        && route.path.contains("{filename}");
    let limit = if attachment {
        instance.attachments.max_bytes
    } else {
        MAX_RESPONSE
    };

    // Only retry idempotent methods. Do not retry redirects, authentication or
    // policy errors. An exhausted/overlong Retry-After also informs watch.
    for attempt in 0.. {
        s.check()?;
        let mut request = s.http.request(method.clone(), url.clone());
        if !body.is_empty() {
            request = request
                .header(header::CONTENT_TYPE, "application/json")
                .body(body.to_vec());
        }
        if !credential.is_empty() {
            let slot = s
                .approved
                .manifest
                .credentials
                .get(credential)
                .context("undeclared plugin credential")?;
            if let Some(key) = &s.keys[credential] {
                request = match slot.scheme.as_str() {
                    "bearer" => request.bearer_auth(key.as_str()),
                    "basic" => request.basic_auth("x-access-token", Some(key.as_str())),
                    _ => bail!("unknown plugin authentication scheme"),
                };
            } else {
                ensure!(!slot.required, "required plugin credential unavailable");
            }
        }
        let response = match request.send() {
            Ok(reply) => reply,
            Err(error) if method != Method::POST && !error.is_builder() => {
                backoff(
                    instance,
                    attempt,
                    None,
                    "plugin connection failed after retries",
                )?;
                continue;
            }
            Err(_) => bail!("plugin request failed"),
        };
        let status = response.status();
        tracing::debug!(status = status.as_u16(), "plugin response");
        if method == Method::GET && s.current.is_some() && matches!(status.as_u16(), 409 | 412) {
            return Err(Conflict(watch::retry_after(response.headers())).into());
        }
        if !status.is_success() {
            let message = format!("plugin returned HTTP {status}. Check endpoint and permissions");
            ensure!(method != Method::POST && transient(status), "{message}");
            backoff(
                instance,
                attempt,
                watch::retry_after(response.headers()),
                &message,
            )?;
            continue;
        }
        let mut bytes = vec![];
        if response.take(limit + 1).read_to_end(&mut bytes).is_err() {
            ensure!(method != Method::POST, "failed to read plugin response");
            backoff(
                instance,
                attempt,
                None,
                "failed to read plugin response after retries",
            )?;
            continue;
        }
        if bytes.len() as u64 > limit {
            if attachment {
                return Err(TooLarge.into());
            }
            bail!("plugin response exceeds 8 MiB. Reduce page_size for listings");
        }
        return Ok(Response {
            status: status.as_u16(),
            body: bytes,
        });
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restrict_routes_methods_and_slots_before_network() -> Result<()> {
        let base = Url::parse("https://wiki.example.org/team%20wiki/")?;
        let routes: Vec<Route> = serde_json::from_str(
            r#"[
            {"method":"GET","path":"rest/content/{id}","credential":"pat"},
            {"method":"GET","path":"download/{id}/*","credential":"pat","attachment":true}
        ]"#,
        )?;
        let mut instance = Instance::default();
        instance.attachments.enabled = true;
        let get = |path| authorize(&base, &routes, "GET", path, "pat", &instance, None);
        let (url, _) = get("download/42/Some%20Name.docx?version=3")?;
        assert_eq!(
            url.as_str(),
            "https://wiki.example.org/team%20wiki/download/42/Some%20Name.docx?version=3"
        );
        assert!(get("rest/content/42").is_ok());
        for path in [
            "https://evil.invalid/rest/content/42",
            "//evil.invalid/rest/content/42",
            "rest/content/search",
            "rest/content/42?a=1#x",
            "rest/content/42\n",
            "download/42/..",
            "download/42/../x",
            "download/42/%2e%2e",
            "download/42/%252e%252e",
            "download/42/a%2Fb",
            "download/42/a%5cb",
            "download/42/file;redirect",
            "download/42/%00",
        ] {
            assert!(get(path).is_err(), "accepted {path}");
        }
        assert!(
            authorize(
                &base,
                &routes,
                "POST",
                "rest/content/42",
                "pat",
                &instance,
                None
            )
            .is_err()
        );
        assert!(
            authorize(
                &base,
                &routes,
                "GET",
                "rest/content/42",
                "other",
                &instance,
                None
            )
            .is_err()
        );
        assert!(
            authorize(
                &base,
                &routes,
                "GET",
                "download/42/a",
                "pat",
                &Instance::default(),
                None
            )
            .is_err()
        );
        assert!(
            check_scope(
                &base,
                &Url::parse("https://wiki.example.org/team%20wiki-extra/page")?
            )
            .is_err()
        );
        assert!(
            check_scope(
                &base,
                &Url::parse("https://a@wiki.example.org/team%20wiki/page")?
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn manifest_binds_queries_ids_and_files_to_scope() -> Result<()> {
        let base = Url::parse("https://wiki.example.org/team/")?;
        let manifest: crate::plugins::Manifest =
            toml::from_str(include_str!("../../plugins/confluence/manifest.toml.in"))?;
        let mut instance = Instance {
            spaces: vec!["OPS".to_owned()],
            ..Default::default()
        };
        instance.attachments.enabled = true;
        let item = Descriptor {
            id: "attachment:5".into(),
            title: "Test file.docx".into(),
            revision: "4".into(),
            format: "docx".into(),
            url: "https://wiki.example.org/team/foo".into(),
            location: "test".into(),
            size: None,
            data: serde_json::json!({"parent_id": "42"}),
        };
        let request = |target: &str| {
            authorize(
                &base,
                &manifest.permissions.http,
                "GET",
                target,
                "pat",
                &instance,
                Some(&item),
            )
        };
        let list = "rest/api/content?spaceKey=OPS&type=page&status=current&expand=version,space&start=0&limit=50";
        assert!(request(list).is_ok());
        assert!(request(&list.replace("OPS", "OTHER")).is_err());
        assert!(request(&format!("{list}&spaceKey=OTHER")).is_err());
        assert!(request(&list.replace("start=0", "start=1&extra=x")).is_err());
        assert!(request(&list.replace("version,space", "version,space,body.storage")).is_err());
        assert!(request("rest/api/content/search?cql=type%3Dattachment%20AND%20space%3D%22OPS%22&expand=container,version&start=0&limit=50").is_ok());
        assert!(request("rest/api/content/5?expand=container,version").is_ok());
        assert!(request("rest/api/content/6?expand=container,version").is_err());
        assert!(request("download/attachments/42/Test%20file.docx?version=4").is_ok());
        for path in [
            "download/attachments/43/Test%20file.docx?version=4",
            "download/attachments/42/Other.docx?version=4",
            "download/attachments/42/Test%20file.docx?version=5",
            "download/attachments/42/Test%20file.docx?version=4&version=5",
        ] {
            assert!(request(path).is_err());
        }
        Ok(())
    }

    #[test]
    fn only_transient_errors_are_retried() {
        for code in [
            StatusCode::FORBIDDEN,
            StatusCode::UNAUTHORIZED,
            StatusCode::FOUND,
            StatusCode::NOT_FOUND,
            StatusCode::UNPROCESSABLE_ENTITY,
        ] {
            assert!(!transient(code));
        }
        for code in [
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::BAD_GATEWAY,
            StatusCode::REQUEST_TIMEOUT,
        ] {
            assert!(transient(code));
        }
    }
}
