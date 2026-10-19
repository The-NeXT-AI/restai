//! S3 multipart primitives. One dispatch per request; no hidden retry/prefetch.
use super::*;
use bytes::Bytes;
use futures_util::StreamExt;
const XML_LIMIT: usize = 64 * 1024;
fn failed() -> Error {
    Error::Protocol("S3 media transfer failed".into())
}
async fn xml(response: reqwest::Response) -> Result<String> {
    if !response.status().is_success()
        || response
            .content_length()
            .is_some_and(|n| n > XML_LIMIT as u64)
    {
        return Err(failed());
    }
    let mut out = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| failed())?;
        if out.len().saturating_add(chunk.len()) > XML_LIMIT {
            return Err(failed());
        }
        out.extend_from_slice(&chunk);
    }
    String::from_utf8(out).map_err(|_| failed())
}
fn parse(xml: &str) -> Result<roxmltree::Document<'_>> {
    let options = roxmltree::ParsingOptions {
        nodes_limit: 4096,
        ..Default::default()
    };
    // CompleteMultipartUpload may send keep-alive whitespace before its XML
    // declaration. Keep the byte/node limits; strip only XML whitespace.
    let xml = xml.trim_start_matches([' ', '\t', '\r', '\n']);
    roxmltree::Document::parse_with_options(xml, options).map_err(|_| failed())
}
fn escaped(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}
impl Store {
    pub async fn get_audio(&self, r: &AudioReference) -> Result<reqwest::Response> {
        let response = self
            .request(Method::GET, &r.key, vec![], HeaderMap::new(), Some(&[]))?
            .send()
            .await
            .map_err(|e| Error::http(e.without_url()))?;
        if response.status() != http::StatusCode::OK
            || response.content_length() != Some(r.content_length)
            || response
                .headers()
                .get("content-encoding")
                .is_some_and(|v| v != "identity")
        {
            return Err(Error::Invalid(
                "S3 audio object missing, changed or has incompatible framing".into(),
            ));
        }
        let mime = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        if mime != r.content_type {
            return Err(Error::Invalid(
                "S3 audio object content type changed".into(),
            ));
        }
        Ok(response)
    }
    pub async fn start_video(&self, key: &str, mime: &str) -> Result<String> {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", mime.parse().map_err(|_| failed())?);
        let result = self
            .request(
                Method::POST,
                key,
                vec![("uploads".into(), String::new())],
                headers,
                Some(&[]),
            )?
            .body(Bytes::new())
            .send()
            .await
            .map_err(|e| Error::http(e.without_url()))?;
        let xml = xml(result).await?;
        let document = parse(&xml)?;
        if document.root_element().tag_name().name() != "InitiateMultipartUploadResult" {
            return Err(failed());
        }
        let id = document
            .descendants()
            .find(|n| n.has_tag_name("UploadId"))
            .and_then(|n| n.text())
            .filter(|s| !s.is_empty() && s.len() <= 1024 && !s.chars().any(char::is_control))
            .ok_or_else(failed)?;
        Ok(id.into())
    }
    pub async fn put_part(&self, key: &str, id: &str, number: u32, part: Bytes) -> Result<String> {
        let mut headers = HeaderMap::new();
        headers.insert(
            "content-length",
            part.len().to_string().parse().expect("integer header"),
        );
        let response = self
            .request(
                Method::PUT,
                key,
                vec![
                    ("uploadId".into(), id.into()),
                    ("partNumber".into(), number.to_string()),
                ],
                headers,
                None,
            )?
            .body(part)
            .send()
            .await
            .map_err(|e| Error::http(e.without_url()))?;
        if !response.status().is_success() {
            return Err(failed());
        }
        let etag = response
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty() && s.len() <= 256)
            .ok_or_else(failed)?
            .to_owned();
        Ok(etag)
    }
    pub async fn complete_video(&self, key: &str, id: &str, parts: &[String]) -> Result<()> {
        let mut body = String::from("<CompleteMultipartUpload>");
        for (n, etag) in parts.iter().enumerate() {
            body.push_str(&format!(
                "<Part><PartNumber>{}</PartNumber><ETag>{}</ETag></Part>",
                n + 1,
                escaped(etag)
            ));
        }
        body.push_str("</CompleteMultipartUpload>");
        let mut headers = HeaderMap::new();
        headers.insert(
            "content-type",
            http::HeaderValue::from_static("application/xml"),
        );
        headers.insert("if-none-match", http::HeaderValue::from_static("*"));
        let response = self
            .request(
                Method::POST,
                key,
                vec![("uploadId".into(), id.into())],
                headers,
                Some(body.as_bytes()),
            )?
            .body(body)
            .send()
            .await
            .map_err(|e| Error::http(e.without_url()))?;
        let xml = xml(response).await?;
        let document = parse(&xml)?;
        // S3 can return HTTP 200 with <Error>: never publish a link on status alone.
        if document.root_element().tag_name().name() != "CompleteMultipartUploadResult"
            || !document
                .descendants()
                .any(|n| n.has_tag_name("ETag") && n.text().is_some_and(|s| !s.is_empty()))
        {
            return Err(failed());
        }
        Ok(())
    }
    pub async fn abort_video(&self, key: &str, id: &str) -> Result<()> {
        let response = self
            .request(
                Method::DELETE,
                key,
                vec![("uploadId".into(), id.into())],
                HeaderMap::new(),
                Some(&[]),
            )?
            .send()
            .await
            .map_err(|e| Error::http(e.without_url()))?;
        if !response.status().is_success() && response.status() != http::StatusCode::NOT_FOUND {
            return Err(failed());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multipart_xml_accepts_keepalive_whitespace_without_enabling_dtd() {
        for root in ["CompleteMultipartUploadResult", "Error"] {
            let xml = format!(
                " \r\n\t<?xml version=\"1.0\" encoding=\"UTF-8\"?><{root}><ETag>completed</ETag></{root}>"
            );
            let parsed = parse(&xml).unwrap();
            assert_eq!(parsed.root_element().tag_name().name(), root);
        }
        assert!(parse(" \n").is_err());
        assert!(parse("<!DOCTYPE x [<!ENTITY secret 'private'>]><x>&secret;</x>").is_err());
        assert!(parse("<CompleteMultipartUploadResult>").is_err());
    }
}
