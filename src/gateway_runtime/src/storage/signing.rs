//! Small S3-only SigV4 surface: fixed origins, canonical signed headers/query.
//! No credential discovery, redirects, cloud SDK runtime or payload buffering.
use crate::{Error, Result};
use http::HeaderMap;
use reqwest::Url;
use ring::{digest, hmac};
use std::{collections::BTreeMap, time::SystemTime};
pub(super) struct Credentials {
    pub id: String,
    pub secret: String,
    pub token: Option<String>,
}
impl PartialEq for Credentials {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.secret == other.secret && self.token == other.token
    }
}
pub(super) fn hex(bytes: &[u8]) -> String {
    const H: &[u8] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(H[(b >> 4) as usize] as char);
        out.push(H[(b & 15) as usize] as char);
    }
    out
}
fn hash(bytes: &[u8]) -> String {
    hex(digest::digest(&digest::SHA256, bytes).as_ref())
}
fn mac(key: &[u8], value: &str) -> Vec<u8> {
    hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), value.as_bytes())
        .as_ref()
        .to_vec()
}
pub(super) fn encode(value: &str, path: bool) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') || path && b == b'/'
        {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(b"0123456789ABCDEF"[(b >> 4) as usize] as char);
            out.push(b"0123456789ABCDEF"[(b & 15) as usize] as char);
        }
    }
    out
}
fn date(now: SystemTime) -> Result<(String, String)> {
    let s = httpdate::fmt_http_date(now);
    let month = match s.get(8..11) {
        Some("Jan") => "01",
        Some("Feb") => "02",
        Some("Mar") => "03",
        Some("Apr") => "04",
        Some("May") => "05",
        Some("Jun") => "06",
        Some("Jul") => "07",
        Some("Aug") => "08",
        Some("Sep") => "09",
        Some("Oct") => "10",
        Some("Nov") => "11",
        Some("Dec") => "12",
        _ => return Err(Error::Config("invalid S3 signing clock".into())),
    };
    let day = format!("{}{}{}", &s[12..16], month, &s[5..7]);
    Ok((
        day.clone(),
        format!("{day}T{}{}{}Z", &s[17..19], &s[20..22], &s[23..25]),
    ))
}
fn host(url: &Url) -> String {
    let raw = url.host_str().expect("validated S3 host");
    let mut host = if raw.contains(':') && !raw.starts_with('[') {
        format!("[{raw}]")
    } else {
        raw.into()
    };
    if let Some(port) = url.port() {
        host.push_str(&format!(":{port}"));
    }
    host
}
fn canonical_headers(headers: &HeaderMap, url: &Url) -> Result<(String, String)> {
    let mut sorted = BTreeMap::from([("host".to_owned(), host(url))]);
    for (key, value) in headers {
        if key == http::header::AUTHORIZATION || key == http::header::HOST {
            continue;
        }
        let value = value
            .to_str()
            .map_err(|_| Error::Invalid("non-text S3 signed header".into()))?
            .split_ascii_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        sorted.insert(key.as_str().into(), value);
    }
    let names = sorted
        .keys()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(";");
    let mut values = String::new();
    for (key, value) in sorted {
        values.push_str(&key);
        values.push(':');
        values.push_str(&value);
        values.push('\n');
    }
    Ok((names, values))
}
fn query(mut pairs: Vec<(String, String)>) -> String {
    pairs.sort();
    pairs
        .into_iter()
        .map(|(k, v)| format!("{}={}", encode(&k, false), encode(&v, false)))
        .collect::<Vec<_>>()
        .join("&")
}
fn canonical_query(pairs: &[(String, String)]) -> String {
    let mut encoded = pairs
        .iter()
        .map(|(k, v)| (encode(k, false), encode(v, false)))
        .collect::<Vec<_>>();
    encoded.sort();
    encoded
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}
fn signature(
    credentials: &Credentials,
    region: &str,
    day: &str,
    timestamp: &str,
    canonical: &str,
) -> String {
    let scope = format!("{day}/{region}/s3/aws4_request");
    let key = mac(format!("AWS4{}", credentials.secret).as_bytes(), day);
    let key = mac(&key, region);
    let key = mac(&key, "s3");
    let key = mac(&key, "aws4_request");
    hex(&mac(
        &key,
        &format!(
            "AWS4-HMAC-SHA256\n{timestamp}\n{scope}\n{}",
            hash(canonical.as_bytes())
        ),
    ))
}
pub(super) fn presign(
    credentials: &Credentials,
    region: &str,
    method: &str,
    mut url: Url,
    headers: &HeaderMap,
    ttl: u64,
    now: SystemTime,
) -> Result<String> {
    let (day, time) = date(now)?;
    let (names, canonical_headers) = canonical_headers(headers, &url)?;
    let mut pairs = url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect::<Vec<_>>();
    pairs.extend([
        ("X-Amz-Algorithm".into(), "AWS4-HMAC-SHA256".into()),
        (
            "X-Amz-Credential".into(),
            format!("{}/{day}/{region}/s3/aws4_request", credentials.id),
        ),
        ("X-Amz-Date".into(), time.clone()),
        ("X-Amz-Expires".into(), ttl.to_string()),
        ("X-Amz-SignedHeaders".into(), names.clone()),
    ]);
    if let Some(token) = &credentials.token {
        pairs.push(("X-Amz-Security-Token".into(), token.clone()));
    }
    let canonical_query = canonical_query(&pairs);
    let canonical = format!(
        "{method}\n{}\n{canonical_query}\n{canonical_headers}\n{names}\nUNSIGNED-PAYLOAD",
        url.path()
    );
    let sig = signature(credentials, region, &day, &time, &canonical);
    url.set_query(Some(&format!("{canonical_query}&X-Amz-Signature={sig}")));
    Ok(url.into())
}
pub(super) fn authorize(
    credentials: &Credentials,
    region: &str,
    method: &str,
    url: &Url,
    headers: &mut HeaderMap,
    payload: Option<&[u8]>,
    now: SystemTime,
) -> Result<()> {
    let (day, time) = date(now)?;
    let payload = payload.map_or_else(|| "UNSIGNED-PAYLOAD".into(), hash);
    headers.insert(
        "x-amz-content-sha256",
        payload.parse().expect("ASCII SHA256"),
    );
    headers.insert("x-amz-date", time.parse().expect("ASCII timestamp"));
    if let Some(token) = &credentials.token {
        let mut value = http::HeaderValue::from_str(token)
            .map_err(|_| Error::Config("invalid S3 session credential".into()))?;
        value.set_sensitive(true);
        headers.insert("x-amz-security-token", value);
    }
    let (names, canonical_headers) = canonical_headers(headers, url)?;
    let pairs = url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect::<Vec<_>>();
    let canonical = format!(
        "{method}\n{}\n{}\n{canonical_headers}\n{names}\n{payload}",
        url.path(),
        canonical_query(&pairs)
    );
    let sig = signature(credentials, region, &day, &time, &canonical);
    let mut value=http::HeaderValue::from_str(&format!("AWS4-HMAC-SHA256 Credential={}/{day}/{region}/s3/aws4_request, SignedHeaders={names}, Signature={sig}",credentials.id)).map_err(|_|Error::Config("invalid S3 access credential".into()))?;
    value.set_sensitive(true);
    headers.insert(http::header::AUTHORIZATION, value);
    Ok(())
}
pub(super) fn set_query(url: &mut Url, pairs: Vec<(String, String)>) {
    url.set_query(Some(&query(pairs)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    fn credentials() -> Credentials {
        Credentials {
            id: "AKIAIOSFODNN7EXAMPLE".into(),
            secret: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
            token: None,
        }
    }
    #[test]
    fn matches_published_aws_s3_presigned_get_vector() {
        let url = presign(
            &credentials(),
            "us-east-1",
            "GET",
            Url::parse("https://examplebucket.s3.amazonaws.com/test.txt").unwrap(),
            &HeaderMap::new(),
            86400,
            SystemTime::UNIX_EPOCH + Duration::from_secs(1369353600),
        )
        .unwrap();
        let url = Url::parse(&url).unwrap();
        let pairs = url.query_pairs().collect::<BTreeMap<_, _>>();
        assert_eq!(pairs["X-Amz-Date"], "20130524T000000Z");
        assert_eq!(
            pairs["X-Amz-Signature"],
            "aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"
        );
    }
    #[test]
    fn presigned_put_binds_length_type_and_overwrite_condition_and_sts_token() {
        let mut credentials = credentials();
        credentials.token = Some("token+/with=escapes".into());
        let mut headers = HeaderMap::new();
        headers.insert("content-length", "4".parse().unwrap());
        headers.insert("content-type", "audio/wav".parse().unwrap());
        headers.insert("if-none-match", "*".parse().unwrap());
        let url = Url::parse("https://s3.example.test:9443/bucket/a%20b.wav").unwrap();
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1369353600);
        let first = presign(&credentials, "auto", "PUT", url.clone(), &headers, 60, now).unwrap();
        let parsed = Url::parse(&first).unwrap();
        let pairs = parsed.query_pairs().collect::<BTreeMap<_, _>>();
        assert_eq!(
            pairs["X-Amz-SignedHeaders"],
            "content-length;content-type;host;if-none-match"
        );
        assert_eq!(pairs["X-Amz-Security-Token"], "token+/with=escapes");
        assert_eq!(parsed.path(), "/bucket/a%20b.wav");
        headers.insert("content-length", "5".parse().unwrap());
        assert_ne!(
            first,
            presign(&credentials, "auto", "PUT", url, &headers, 60, now).unwrap()
        );
        assert!(!first.contains(&credentials.secret));
    }
    #[test]
    fn canonical_query_encodes_before_sorting_and_signature_headers_are_sensitive() {
        assert_eq!(
            canonical_query(&[("z".into(), "1".into()), ("é".into(), "a+b/c=".into())]),
            "%C3%A9=a%2Bb%2Fc%3D&z=1"
        );
        let mut headers = HeaderMap::new();
        let url = Url::parse("https://s3.test/bucket/key?uploads=").unwrap();
        authorize(
            &credentials(),
            "us-east-1",
            "POST",
            &url,
            &mut headers,
            Some(b""),
            SystemTime::UNIX_EPOCH + Duration::from_secs(1369353600),
        )
        .unwrap();
        assert!(headers["authorization"].is_sensitive());
        assert_eq!(
            headers["x-amz-content-sha256"],
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }
}
