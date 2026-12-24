//! Bounded, document-literal SOAP transport for independently verified contracts.
//!
//! A SOAP response or fault alone does not establish a financial outcome.
use crate::{Failure, GatewayError, http};
use reqwest::header::{HeaderMap, HeaderValue};
use roxmltree::{Document, Node, ParsingOptions};
use std::{fmt, time::Duration};
use thiserror::Error;
use url::Url;

const SOAP11: &str = "http://schemas.xmlsoap.org/soap/envelope/";
const SOAP12: &str = "http://www.w3.org/2003/05/soap-envelope";
const MAX_DEPTH: usize = 32;
const MAX_NODES: u32 = 1024;

/// Wire version selected from the provider contract.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SoapVersion {
    V11,
    V12,
}

impl SoapVersion {
    fn namespace(self) -> &'static str {
        match self {
            Self::V11 => SOAP11,
            Self::V12 => SOAP12,
        }
    }
}

/// Standard fault classes. Unrecognized or provider-defined codes are redacted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SoapFaultCode {
    Sender,
    Receiver,
    VersionMismatch,
    MustUnderstand,
    DataEncodingUnknown,
    Other,
}

/// Errors contain no endpoint, XML, credentials or provider-supplied fault details.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum SoapError {
    #[error("invalid SOAP configuration: {0}")]
    Configuration(GatewayError),
    #[error("invalid or oversized SOAP request")]
    InvalidRequest,
    #[error("invalid, ambiguous or unsupported SOAP response")]
    InvalidResponse,
    #[error("SOAP transport failed: {0}")]
    Transport(#[from] Failure),
    #[error("SOAP fault {code:?} (HTTP {http_status})")]
    Fault {
        code: SoapFaultCode,
        http_status: u16,
    },
}

/// A namespace-qualified XML element name. An empty namespace means unqualified.
#[derive(Clone, Eq, PartialEq)]
pub struct SoapName {
    namespace: String,
    local: String,
}

impl SoapName {
    pub fn new(namespace: &str, local: &str) -> Result<Self, SoapError> {
        if local.is_empty()
            || local.len() > 128
            || namespace.len() > 1024
            || !local.bytes().enumerate().all(|(index, b)| {
                b.is_ascii_alphabetic()
                    || b == b'_'
                    || (index > 0 && (b.is_ascii_digit() || matches!(b, b'-' | b'.')))
            })
            || !namespace.chars().all(xml_character)
            || namespace.chars().any(char::is_whitespace)
            || matches!(
                namespace,
                "http://www.w3.org/XML/1998/namespace" | "http://www.w3.org/2000/xmlns/"
            )
        {
            return Err(SoapError::InvalidRequest);
        }
        Ok(Self {
            namespace: namespace.to_owned(),
            local: local.to_owned(),
        })
    }

    fn matches(&self, node: Node<'_, '_>) -> bool {
        node.is_element()
            && node.tag_name().namespace().unwrap_or("") == self.namespace
            && node.tag_name().name() == self.local
    }
}

enum Content {
    Text(String),
    Children(Vec<SoapElement>),
}

/// A single scalar or nested document-literal element. Debug output is redacted.
pub struct SoapElement {
    name: SoapName,
    content: Content,
    depth: usize,
    nodes: u32,
}

impl fmt::Debug for SoapElement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SoapElement([redacted])")
    }
}

impl SoapElement {
    pub fn scalar(name: SoapName, value: impl Into<String>) -> Result<Self, SoapError> {
        let value = value.into();
        if value.len() > http::BODY_LIMIT || !value.chars().all(xml_character) {
            return Err(SoapError::InvalidRequest);
        }
        Ok(Self {
            name,
            content: Content::Text(value),
            depth: 1,
            nodes: 1,
        })
    }

    pub fn nested(name: SoapName, children: Vec<Self>) -> Result<Self, SoapError> {
        if children.len() > MAX_NODES as usize || !unique_names(&children) {
            return Err(SoapError::InvalidRequest);
        }
        let depth = 1 + children.iter().map(|child| child.depth).max().unwrap_or(0);
        let nodes = 1 + children.iter().map(|child| child.nodes).sum::<u32>();
        if depth > MAX_DEPTH - 2 || nodes > MAX_NODES - 2 {
            return Err(SoapError::InvalidRequest);
        }
        Ok(Self {
            name,
            content: Content::Children(children),
            depth,
            nodes,
        })
    }

    /// Access scalar text without numeric coercion or trimming.
    pub fn text(&self) -> Result<&str, SoapError> {
        match &self.content {
            Content::Text(value) => Ok(value),
            Content::Children(_) => Err(SoapError::InvalidResponse),
        }
    }

    /// Access a required direct child by its expanded name.
    pub fn child(&self, name: &SoapName) -> Result<&Self, SoapError> {
        match &self.content {
            Content::Children(children) => children
                .iter()
                .find(|child| child.name == *name)
                .ok_or(SoapError::InvalidResponse),
            Content::Text(_) => Err(SoapError::InvalidResponse),
        }
    }

    fn write(&self, output: &mut String, depth: usize, nodes: &mut u32) -> Result<(), SoapError> {
        *nodes += 1;
        if depth > MAX_DEPTH || *nodes > MAX_NODES {
            return Err(SoapError::InvalidRequest);
        }
        append(output, "<")?;
        append(output, &self.name.local)?;
        append(output, " xmlns=\"")?;
        escape(output, &self.name.namespace)?;
        append(output, "\">")?;
        match &self.content {
            Content::Text(value) => escape(output, value)?,
            Content::Children(children) => {
                for child in children {
                    child.write(output, depth + 1, nodes)?;
                }
            }
        }
        append(output, "</")?;
        append(output, &self.name.local)?;
        append(output, ">")
    }
}

fn unique_names(children: &[SoapElement]) -> bool {
    let mut names = std::collections::HashSet::new();
    children.iter().all(|child| names.insert(&child.name.local))
}

fn xml_character(ch: char) -> bool {
    matches!(ch, '\t' | '\n' | '\r' | '\u{20}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}')
}

fn append(output: &mut String, value: &str) -> Result<(), SoapError> {
    if value.len() > http::BODY_LIMIT - output.len() {
        return Err(SoapError::InvalidRequest);
    }
    output.push_str(value);
    Ok(())
}

fn escape(output: &mut String, value: &str) -> Result<(), SoapError> {
    for ch in value.chars() {
        let mut bytes = [0; 4];
        append(
            output,
            match ch {
                '&' => "&amp;",
                '<' => "&lt;",
                '>' => "&gt;",
                '"' => "&quot;",
                '\'' => "&apos;",
                '\r' => "&#13;",
                _ => ch.encode_utf8(&mut bytes),
            },
        )?;
    }
    Ok(())
}

/// A SOAP action and a single namespace-qualified operation element.
/// It accepts no raw XML, caller-provided HTTP headers or arbitrary envelope markup.
pub struct SoapRequest {
    action: String,
    operation: SoapElement,
}

impl fmt::Debug for SoapRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SoapRequest([redacted])")
    }
}

impl SoapRequest {
    pub fn new(action: &str, operation: SoapElement) -> Result<Self, SoapError> {
        if action.len() > 1024
            || !action
                .bytes()
                .all(|b| b.is_ascii_graphic() && !matches!(b, b'"' | b'\\'))
            || operation.name.namespace.is_empty()
            || matches!(operation.name.namespace.as_str(), SOAP11 | SOAP12)
        {
            return Err(SoapError::InvalidRequest);
        }
        Ok(Self {
            action: action.to_owned(),
            operation,
        })
    }

    fn wire(&self, version: SoapVersion) -> Result<(HeaderMap, String, Vec<u8>), SoapError> {
        let mut body = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><s:Envelope xmlns:s=\"{}\"><s:Body>",
            version.namespace()
        );
        let mut nodes = 2;
        self.operation.write(&mut body, 3, &mut nodes)?;
        append(&mut body, "</s:Body></s:Envelope>")?;
        let mut headers = HeaderMap::new();
        let content_type = match version {
            SoapVersion::V11 => {
                headers.insert(
                    "soapaction",
                    HeaderValue::from_str(&format!("\"{}\"", self.action))
                        .map_err(|_| SoapError::InvalidRequest)?,
                );
                "text/xml; charset=utf-8".to_owned()
            }
            SoapVersion::V12 if self.action.is_empty() => {
                "application/soap+xml; charset=utf-8".to_owned()
            }
            SoapVersion::V12 => {
                if Url::parse(&self.action).is_err() {
                    return Err(SoapError::InvalidRequest);
                }
                format!(
                    "application/soap+xml; charset=utf-8; action=\"{}\"",
                    self.action
                )
            }
        };
        Ok((headers, content_type, body.into_bytes()))
    }
}

/// A SOAP client bound to a single HTTPS endpoint and explicit wire version.
/// An uncertain outcome must be resolved using the verified provider contract.
#[derive(Clone)]
pub struct SoapClient {
    endpoint: Url,
    version: SoapVersion,
    client: reqwest::Client,
    #[cfg(test)]
    fixture: Option<SoapFixture>,
}

#[cfg(test)]
type SoapFixture = std::sync::Arc<
    dyn Fn(&HeaderMap, &str, &[u8]) -> Result<http::Response, Failure> + Send + Sync,
>;

impl SoapClient {
    /// Use a provider endpoint confirmed by the merchant contract.
    pub fn new(endpoint: &str, version: SoapVersion, timeout: Duration) -> Result<Self, SoapError> {
        let invalid = SoapError::Configuration(GatewayError::InvalidConfiguration);
        let endpoint = Url::parse(endpoint).map_err(|_| invalid)?;
        if endpoint.scheme() != "https"
            || endpoint.host_str().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.fragment().is_some()
            || endpoint.query().is_some()
        {
            return Err(invalid);
        }
        Ok(Self {
            endpoint,
            version,
            client: http::client(timeout).map_err(SoapError::Configuration)?,
            #[cfg(test)]
            fixture: None,
        })
    }

    /// Send once and require the expected expanded response operation name.
    /// HTTP errors, faults and malformed replies are never retried.
    pub async fn call(
        &self,
        request: &SoapRequest,
        expected: &SoapName,
    ) -> Result<SoapElement, SoapError> {
        if expected.namespace.is_empty() || matches!(expected.namespace.as_str(), SOAP11 | SOAP12) {
            return Err(SoapError::InvalidRequest);
        }
        let (headers, content_type, body) = request.wire(self.version)?;
        #[cfg(test)]
        if let Some(fixture) = &self.fixture {
            let response = fixture(&headers, &content_type, &body)?;
            return parse_response(
                self.version,
                response.status.as_u16(),
                &response.body,
                expected,
            );
        }
        let accept = match self.version {
            SoapVersion::V11 => "text/xml",
            SoapVersion::V12 => "application/soap+xml",
        };
        let response = http::read_with_media(
            self.client.post(self.endpoint.clone()),
            headers,
            body,
            accept,
            &content_type,
        )
        .await?;
        parse_response(
            self.version,
            response.status.as_u16(),
            &response.body,
            expected,
        )
    }
}

fn parse_response(
    version: SoapVersion,
    status: u16,
    bytes: &[u8],
    expected: &SoapName,
) -> Result<SoapElement, SoapError> {
    let invalid = SoapError::InvalidResponse;
    if bytes.len() > http::BODY_LIMIT {
        return Err(Failure::ResponseTooLarge.into());
    }
    let xml = std::str::from_utf8(bytes).map_err(|_| invalid)?;
    let document = Document::parse_with_options(
        xml,
        ParsingOptions {
            allow_dtd: false,
            nodes_limit: MAX_NODES,
            entity_resolver: None,
        },
    )
    .map_err(|_| invalid)?;
    // The parser bounds nodes before allocation and rejects DTDs. Check depth before
    // recursively constructing the smaller typed response tree.
    for node in document.descendants() {
        if node.is_pi()
            || node
                .ancestors()
                .filter(Node::is_element)
                .take(MAX_DEPTH + 1)
                .count()
                > MAX_DEPTH
        {
            return Err(invalid);
        }
    }
    let ns = version.namespace();
    let envelope = document.root_element();
    if !envelope.has_tag_name((ns, "Envelope")) || envelope.attributes().len() != 0 {
        return Err(invalid);
    }
    let outer = elements(envelope)?;
    let body = match outer.as_slice() {
        [body] => *body,
        [header, body]
            if header.has_tag_name((ns, "Header"))
                && header.attributes().len() == 0
                && elements(*header)?.is_empty() =>
        {
            *body
        }
        _ => return Err(invalid),
    };
    if !body.has_tag_name((ns, "Body")) || body.attributes().len() != 0 {
        return Err(invalid);
    }
    let parts = elements(body)?;
    let [payload] = parts.as_slice() else {
        return Err(invalid);
    };
    if payload.has_tag_name((ns, "Fault")) {
        return Err(SoapError::Fault {
            code: fault_code(version, *payload)?,
            http_status: status,
        });
    }
    // This client handles synchronous request-response messages. A 202 or
    // other non-200 response cannot establish a completed operation.
    if status != 200 {
        return Err(Failure::HttpStatus(status).into());
    }
    if expected.namespace.is_empty() || !expected.matches(*payload) {
        return Err(invalid);
    }
    convert(*payload)
}

fn elements<'a, 'input>(node: Node<'a, 'input>) -> Result<Vec<Node<'a, 'input>>, SoapError> {
    if node.children().any(|child| {
        child.is_text()
            && child
                .text()
                .is_some_and(|s| !s.chars().all(|ch| matches!(ch, ' ' | '\t' | '\r' | '\n')))
    }) {
        return Err(SoapError::InvalidResponse);
    }
    let children: Vec<_> = node.children().filter(Node::is_element).collect();
    let mut names = std::collections::HashSet::new();
    if !children
        .iter()
        .all(|child| names.insert(child.tag_name().name()))
    {
        return Err(SoapError::InvalidResponse);
    }
    Ok(children)
}

fn scalar_text(node: Node<'_, '_>) -> Result<String, SoapError> {
    if node.children().any(|child| child.is_element()) {
        return Err(SoapError::InvalidResponse);
    }
    Ok(node
        .children()
        .filter(Node::is_text)
        .filter_map(|child| child.text())
        .collect())
}

fn convert(node: Node<'_, '_>) -> Result<SoapElement, SoapError> {
    let invalid = SoapError::InvalidResponse;
    if node.attributes().len() != 0 {
        // Encoded references, nil, polymorphism and other attributes require
        // provider-specific contract support.
        return Err(invalid);
    }
    let name = SoapName::new(
        node.tag_name().namespace().unwrap_or(""),
        node.tag_name().name(),
    )
    .map_err(|_| invalid)?;
    if node.children().any(|child| child.is_element()) {
        let children = elements(node)?
            .into_iter()
            .map(convert)
            .collect::<Result<Vec<_>, _>>()?;
        SoapElement::nested(name, children).map_err(|_| invalid)
    } else {
        SoapElement::scalar(name, scalar_text(node)?).map_err(|_| invalid)
    }
}

fn required<'a, 'input>(
    parent: Node<'a, 'input>,
    ns: Option<&str>,
    name: &str,
) -> Result<Node<'a, 'input>, SoapError> {
    let mut matches = parent.children().filter(|child| {
        child.is_element()
            && child.tag_name().namespace().unwrap_or("") == ns.unwrap_or("")
            && child.tag_name().name() == name
    });
    let element = matches.next().ok_or(SoapError::InvalidResponse)?;
    if matches.next().is_some() {
        return Err(SoapError::InvalidResponse);
    }
    Ok(element)
}

fn fault_code(version: SoapVersion, fault: Node<'_, '_>) -> Result<SoapFaultCode, SoapError> {
    let ns = version.namespace();
    elements(fault)?;
    let (value_node, reason) = match version {
        SoapVersion::V11 => (
            required(fault, None, "faultcode")?,
            required(fault, None, "faultstring")?,
        ),
        SoapVersion::V12 => {
            let code = required(fault, Some(ns), "Code")?;
            let reason = required(fault, Some(ns), "Reason")?;
            elements(code)?;
            elements(reason)?;
            (
                required(code, Some(ns), "Value")?,
                required(reason, Some(ns), "Text")?,
            )
        }
    };
    if scalar_text(reason)?.trim().is_empty() {
        return Err(SoapError::InvalidResponse);
    }
    let value = scalar_text(value_node)?;
    let (prefix, local) = match value.trim().split_once(':') {
        Some((prefix, local)) if !prefix.is_empty() && !local.contains(':') => {
            (Some(prefix), local)
        }
        Some(_) => return Err(SoapError::InvalidResponse),
        None => (None, value.trim()),
    };
    if local.is_empty() {
        return Err(SoapError::InvalidResponse);
    }
    let resolved = value_node.lookup_namespace_uri(prefix);
    if prefix.is_some() && resolved.is_none() {
        return Err(SoapError::InvalidResponse);
    }
    if resolved != Some(ns) {
        return Ok(SoapFaultCode::Other);
    }
    Ok(match (version, local) {
        (SoapVersion::V11, "Client") | (SoapVersion::V12, "Sender") => SoapFaultCode::Sender,
        (SoapVersion::V11, "Server") | (SoapVersion::V12, "Receiver") => SoapFaultCode::Receiver,
        (_, "VersionMismatch") => SoapFaultCode::VersionMismatch,
        (_, "MustUnderstand") => SoapFaultCode::MustUnderstand,
        (SoapVersion::V12, "DataEncodingUnknown") => SoapFaultCode::DataEncodingUnknown,
        _ => SoapFaultCode::Other,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(ns: &str, local: &str) -> SoapName {
        SoapName::new(ns, local).unwrap()
    }

    fn envelope(version: SoapVersion, payload: &str) -> String {
        format!(
            "<e:Envelope xmlns:e=\"{}\"><e:Body>{payload}</e:Body></e:Envelope>",
            version.namespace()
        )
    }

    #[test]
    fn serialization_escapes_values_and_selects_wire_version() {
        let secret = "secret<&\"'\r>";
        let operation = SoapElement::nested(
            name("urn:provider", "Pay"),
            vec![SoapElement::scalar(name("", "password"), secret).unwrap()],
        )
        .unwrap();
        let request = SoapRequest::new("urn:pay", operation).unwrap();
        for version in [SoapVersion::V11, SoapVersion::V12] {
            let (headers, media, body) = request.wire(version).unwrap();
            let xml = std::str::from_utf8(&body).unwrap();
            assert!(xml.contains("secret&lt;&amp;&quot;&apos;&#13;&gt;"));
            let parsed = Document::parse(xml).unwrap();
            let password = parsed
                .descendants()
                .find(|node| node.has_tag_name("password"))
                .unwrap();
            assert_eq!(password.tag_name().namespace().unwrap_or(""), "");
            assert_eq!(password.text(), Some(secret));
            assert_eq!(
                parsed.root_element().tag_name().namespace(),
                Some(version.namespace())
            );
            match version {
                SoapVersion::V11 => {
                    assert_eq!(headers["soapaction"], "\"urn:pay\"");
                    assert_eq!(media, "text/xml; charset=utf-8");
                }
                SoapVersion::V12 => {
                    assert!(!headers.contains_key("soapaction"));
                    assert_eq!(
                        media,
                        "application/soap+xml; charset=utf-8; action=\"urn:pay\""
                    );
                }
            }
        }
        assert!(!format!("{request:?}").contains("secret"));
    }

    #[test]
    fn request_validation_and_limits() {
        assert!(SoapName::new("urn:x", "a><b").is_err());
        assert!(SoapName::new("urn:x\n", "a").is_err());
        assert!(SoapElement::scalar(name("", "a"), "\0").is_err());
        let op = SoapElement::scalar(name("urn:p", "Pay"), "ok").unwrap();
        assert!(SoapRequest::new("x\"\r\n", op).is_err());
        let mut op = SoapElement::scalar(name("urn:p", "a"), "x").unwrap();
        for _ in 1..MAX_DEPTH - 2 {
            op = SoapElement::nested(name("urn:p", "a"), vec![op]).unwrap();
        }
        assert!(SoapElement::nested(name("urn:p", "a"), vec![op]).is_err());

        let op = SoapElement::scalar(name("urn:p", "a"), "&".repeat(http::BODY_LIMIT)).unwrap();
        assert!(
            SoapRequest::new("", op)
                .unwrap()
                .wire(SoapVersion::V11)
                .is_err()
        );
        let op = SoapElement::scalar(name("urn:p", "a"), "x").unwrap();
        let (headers, _, _) = SoapRequest::new("", op)
            .unwrap()
            .wire(SoapVersion::V11)
            .unwrap();
        assert_eq!(headers["soapaction"], "\"\"");
        let op = SoapElement::scalar(name("urn:p", "a"), "x").unwrap();
        assert!(
            SoapRequest::new("relative", op)
                .unwrap()
                .wire(SoapVersion::V12)
                .is_err()
        );
    }

    #[test]
    fn parsed_response_requires_namespace_and_unique_fields() {
        let xml = envelope(
            SoapVersion::V11,
            "<p:Result xmlns:p=\"urn:p\"><id>123&amp;4</id><p:amount>500</p:amount></p:Result>",
        );
        let result = parse_response(
            SoapVersion::V11,
            200,
            xml.as_bytes(),
            &name("urn:p", "Result"),
        )
        .unwrap();
        assert_eq!(
            result.child(&name("", "id")).unwrap().text().unwrap(),
            "123&4"
        );
        assert_eq!(
            result
                .child(&name("urn:p", "amount"))
                .unwrap()
                .text()
                .unwrap(),
            "500"
        );
        assert!(result.child(&name("", "amount")).is_err());
        assert!(!format!("{result:?}").contains("123"));
        assert!(
            parse_response(
                SoapVersion::V12,
                200,
                xml.as_bytes(),
                &name("urn:p", "Result")
            )
            .is_err()
        );
        assert!(
            parse_response(
                SoapVersion::V11,
                200,
                xml.as_bytes(),
                &name("urn:other", "Result")
            )
            .is_err()
        );
        for body in [
            "<p:Result xmlns:p=\"urn:p\"><id>1</id><id>2</id></p:Result>",
            "<p:Result xmlns:p=\"urn:p\"><id>1</id><p:id>2</p:id></p:Result>",
            "<p:Result xmlns:p=\"urn:p\">unsafe<id>1</id></p:Result>",
            "<p:Result xmlns:p=\"urn:p\"><id href=\"external\"/></p:Result>",
            "<p:Result xmlns:p=\"urn:p\"/><p:Result xmlns:p=\"urn:p\"/>",
            "<p:Result xmlns:p=\"urn:p\"><x:id>1</x:id></p:Result>",
        ] {
            let xml = envelope(SoapVersion::V11, body);
            assert_eq!(
                parse_response(
                    SoapVersion::V11,
                    200,
                    xml.as_bytes(),
                    &name("urn:p", "Result")
                )
                .unwrap_err(),
                SoapError::InvalidResponse
            );
        }
    }

    #[test]
    fn malicious_or_malformed_xml_fails_closed() {
        let valid = envelope(
            SoapVersion::V11,
            "<p:Result xmlns:p=\"urn:p\">ok</p:Result>",
        );
        let deep = envelope(
            SoapVersion::V11,
            &format!(
                "<p:Result xmlns:p=\"urn:p\">{}{}</p:Result>",
                "<x>".repeat(MAX_DEPTH),
                "</x>".repeat(MAX_DEPTH)
            ),
        );
        let wide = envelope(
            SoapVersion::V11,
            &format!(
                "<p:Result xmlns:p=\"urn:p\">{}</p:Result>",
                "<x/>".repeat(MAX_NODES as usize)
            ),
        );
        for xml in [
            format!("<!DOCTYPE e:Envelope SYSTEM 'file:///secret'>{valid}"),
            format!(
                "<!DOCTYPE e:Envelope [<!ENTITY x SYSTEM 'https://example.invalid/secret'>]>{valid}"
            ),
            format!("<!DOCTYPE e:Envelope [<!ENTITY x 'aaa'><!ENTITY y '&x;&x;'>]>{valid}"),
            format!("<!DOCTYPE e:Envelope>{valid}"),
            format!("{valid}<extra/>"),
            valid.replace("ok", "&undefined;"),
            valid.replace("ok", "<?processing instruction?>"),
            valid.replace("</p:Result>", "</x>"),
            deep,
            wide,
        ] {
            assert_eq!(
                parse_response(
                    SoapVersion::V11,
                    200,
                    xml.as_bytes(),
                    &name("urn:p", "Result")
                )
                .unwrap_err(),
                SoapError::InvalidResponse
            );
        }
        let over = vec![b' '; http::BODY_LIMIT + 1];
        assert_eq!(
            parse_response(SoapVersion::V11, 200, &over, &name("urn:p", "Result")).unwrap_err(),
            SoapError::Transport(Failure::ResponseTooLarge)
        );
        assert!(parse_response(SoapVersion::V11, 200, &[0xff], &name("urn:p", "Result")).is_err());
    }

    #[test]
    fn response_budget_counts_the_entire_utf8_envelope() {
        let expected = name("urn:offline", "Receipt");
        for version in [SoapVersion::V11, SoapVersion::V12] {
            let mut xml = envelope(version, "<r:Receipt xmlns:r=\"urn:offline\">ok</r:Receipt>");
            let remaining = http::BODY_LIMIT - xml.len();
            xml.push_str(&" ".repeat(remaining));
            assert_eq!(
                parse_response(version, 200, xml.as_bytes(), &expected)
                    .unwrap()
                    .text()
                    .unwrap(),
                "ok"
            );
            xml.push(' ');
            assert_eq!(
                parse_response(version, 200, xml.as_bytes(), &expected).unwrap_err(),
                SoapError::Transport(Failure::ResponseTooLarge)
            );
        }
    }

    #[test]
    fn fault_classification_is_namespace_aware_and_redacted() {
        let secret = "merchant credential data";
        let result = name("urn:p", "Result");
        let fault = envelope(
            SoapVersion::V11,
            &format!(
                "<e:Fault><faultcode>e:Server</faultcode><faultstring>{secret}</faultstring></e:Fault>"
            ),
        );
        let error = parse_response(SoapVersion::V11, 500, fault.as_bytes(), &result).unwrap_err();
        assert_eq!(
            error,
            SoapError::Fault {
                code: SoapFaultCode::Receiver,
                http_status: 500
            }
        );
        assert!(!format!("{error:?} {error}").contains(secret));
        let fault = envelope(
            SoapVersion::V12,
            "<e:Fault><e:Code><e:Value>e:Sender</e:Value></e:Code><e:Reason><e:Text xml:lang=\"en\">failure</e:Text></e:Reason></e:Fault>",
        );
        assert_eq!(
            parse_response(SoapVersion::V12, 400, fault.as_bytes(), &result).unwrap_err(),
            SoapError::Fault {
                code: SoapFaultCode::Sender,
                http_status: 400
            }
        );
        let spoof = envelope(
            SoapVersion::V11,
            "<e:Fault xmlns:p=\"urn:p\"><faultcode>p:Server</faultcode><faultstring>failure</faultstring></e:Fault>",
        );
        assert_eq!(
            parse_response(SoapVersion::V11, 500, spoof.as_bytes(), &result).unwrap_err(),
            SoapError::Fault {
                code: SoapFaultCode::Other,
                http_status: 500
            }
        );
        let duplicate = envelope(
            SoapVersion::V11,
            "<e:Fault><faultcode>e:Server</faultcode><faultcode>e:Client</faultcode><faultstring>failure</faultstring></e:Fault>",
        );
        assert_eq!(
            parse_response(SoapVersion::V11, 500, duplicate.as_bytes(), &result).unwrap_err(),
            SoapError::InvalidResponse
        );
        let success = envelope(
            SoapVersion::V11,
            "<p:Result xmlns:p=\"urn:p\">ok</p:Result>",
        );
        assert_eq!(
            parse_response(SoapVersion::V11, 503, success.as_bytes(), &result).unwrap_err(),
            SoapError::Transport(Failure::HttpStatus(503))
        );
        assert_eq!(
            parse_response(SoapVersion::V11, 202, success.as_bytes(), &result).unwrap_err(),
            SoapError::Transport(Failure::HttpStatus(202))
        );
    }

    #[test]
    fn client_configuration_rejects_unsafe_endpoints() {
        for endpoint in [
            "http://example.invalid/soap",
            "https://user:password@example.invalid/soap",
            "https://example.invalid/soap#fragment",
            "https://example.invalid/soap?credential=value",
        ] {
            assert!(SoapClient::new(endpoint, SoapVersion::V11, Duration::from_secs(5)).is_err());
        }
        assert!(
            SoapClient::new(
                "https://example.invalid/soap",
                SoapVersion::V12,
                Duration::ZERO
            )
            .is_err()
        );
        assert!(
            SoapClient::new(
                "https://example.invalid/soap",
                SoapVersion::V11,
                Duration::from_secs(61)
            )
            .is_err()
        );
        assert!(
            SoapClient::new(
                "https://example.invalid/soap",
                SoapVersion::V11,
                Duration::from_secs(5)
            )
            .is_ok()
        );
    }

    #[tokio::test]
    async fn one_dispatch_and_uncertain_transport_failure() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let mut client = SoapClient::new(
            "https://example.invalid/soap",
            SoapVersion::V11,
            Duration::from_secs(5),
        )
        .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        client.fixture = Some(Arc::new(move |headers, content_type, body| {
            observed.fetch_add(1, Ordering::SeqCst);
            assert_eq!(headers["soapaction"], "\"urn:pay\"");
            assert_eq!(content_type, "text/xml; charset=utf-8");
            assert!(
                std::str::from_utf8(body)
                    .unwrap()
                    .contains("<Pay xmlns=\"urn:p\">")
            );
            Err(Failure::Timeout)
        }));
        let request = SoapRequest::new(
            "urn:pay",
            SoapElement::scalar(name("urn:p", "Pay"), "secret").unwrap(),
        )
        .unwrap();
        assert_eq!(
            client
                .call(&request, &name("", "Result"))
                .await
                .unwrap_err(),
            SoapError::InvalidRequest
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            client
                .call(&request, &name("urn:p", "Result"))
                .await
                .unwrap_err(),
            SoapError::Transport(Failure::Timeout)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
