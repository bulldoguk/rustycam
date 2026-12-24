use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use chrono::Utc;
use quick_xml::escape::resolve_predefined_entity;
use quick_xml::events::{BytesRef, Event};
use quick_xml::{Reader, XmlVersion};
use rand::RngCore;
use sha1::{Digest, Sha1};
use tracing::{debug, warn};

use crate::config::CameraConfig;

// Topics we treat as trigger events. Reolink firmware varies — unknown
// topics are logged so you can add them here.
const TRIGGER_TOPICS: &[&str] = &[
    "MotionAlarm",
    "MotionRegionDetector",
    "PeopleDetection",
    "DogCatDetection",
    "FaceDetection",
    "VehicleDetection",
    "FieldDetector",
    "ObjectsInside",
    "MyRuleDetector",
];

// Known topics we deliberately ignore — no warning logged for these.
// CellMotionDetector is Reolink's grid-based motion; too noisy to trigger on.
// Unused since 0.1.13 restored full topic logging for diagnostics; kept for when they are silenced again.
#[allow(dead_code)]
const IGNORED_TOPICS: &[&str] = &["CellMotionDetector", "AudioAlarm"];

#[derive(Debug, Clone)]
pub struct OnvifEvent {
    pub topic: String,
    pub is_active: bool,
}

// ── Auth ─────────────────────────────────────────────────────────────────────

fn ws_security_header(username: &str, password: &str) -> String {
    let mut nonce_raw = [0u8; 16];
    rand::rng().fill_bytes(&mut nonce_raw);
    let nonce_b64 = B64.encode(nonce_raw);
    let created = Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();

    // PasswordDigest = Base64(SHA1(nonce_bytes + created + password))
    let mut hasher = Sha1::new();
    hasher.update(nonce_raw);
    hasher.update(created.as_bytes());
    hasher.update(password.as_bytes());
    let digest = B64.encode(hasher.finalize());

    // Returns only the inner Security element; soap_post wraps it in <s:Header>
    format!(
        r#"<wsse:Security xmlns:wsse="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd"
                   xmlns:wsu="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd"
                   s:mustUnderstand="1">
      <wsse:UsernameToken>
        <wsse:Username>{username}</wsse:Username>
        <wsse:Password Type="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd#PasswordDigest">{digest}</wsse:Password>
        <wsse:Nonce EncodingType="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd#Base64Binary">{nonce_b64}</wsse:Nonce>
        <wsu:Created>{created}</wsu:Created>
      </wsse:UsernameToken>
    </wsse:Security>"#
    )
}

// ── SOAP helper ──────────────────────────────────────────────────────────────

async fn soap_post(
    client: &reqwest::Client,
    url: &str,
    action: &str,
    security_element: &str,
    body: &str,
) -> Result<String> {
    let envelope = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"
            xmlns:wsa="http://www.w3.org/2005/08/addressing"
            xmlns:tev="http://www.onvif.org/ver10/events/wsdl"
            xmlns:wsnt="http://docs.oasis-open.org/wsn/b-2"
            xmlns:tt="http://www.onvif.org/ver10/schema">
  <s:Header>
    {security_element}
    <wsa:Action s:mustUnderstand="1">{action}</wsa:Action>
    <wsa:To s:mustUnderstand="1">{url}</wsa:To>
  </s:Header>
  <s:Body>{body}</s:Body>
</s:Envelope>"#
    );

    let response = client
        .post(url)
        .header("Content-Type", "application/soap+xml; charset=utf-8")
        .header("SOAPAction", action)
        .body(envelope)
        .send()
        .await
        .with_context(|| format!("SOAP request to {url} failed"))?;

    let status = response.status();
    let text = response.text().await?;

    if !status.is_success() {
        bail!("SOAP {url} returned {status}: {text}");
    }

    Ok(text)
}

// ── Public API ────────────────────────────────────────────────────────────────

/// Create a pull-point subscription and return the subscription endpoint URL.
pub async fn subscribe(client: &reqwest::Client, cam: &CameraConfig) -> Result<String> {
    let url = cam.onvif_event_url();
    let auth = ws_security_header(&cam.username, &cam.password);

    let body = r#"<tev:CreatePullPointSubscription>
      <tev:InitialTerminationTime>PT1H</tev:InitialTerminationTime>
    </tev:CreatePullPointSubscription>"#;

    let resp = soap_post(
        client,
        &url,
        "http://www.onvif.org/ver10/events/wsdl/EventPortType/CreatePullPointSubscriptionRequest",
        &auth,
        body,
    )
    .await?;

    let endpoint = extract_text(&resp, "Address").unwrap_or_else(|| url.clone());

    tracing::info!("[{}] ONVIF subscription endpoint: {endpoint}", cam.id);
    Ok(endpoint)
}

/// Long-poll for events. The camera holds the connection for up to `timeout_secs`
/// and returns immediately when events are available. Returns only active/trigger events.
pub async fn pull_messages(
    client: &reqwest::Client,
    endpoint: &str,
    cam: &CameraConfig,
    timeout_secs: u32,
) -> Result<Vec<OnvifEvent>> {
    let auth = ws_security_header(&cam.username, &cam.password);

    let body = format!(
        r#"<tev:PullMessages>
      <tev:Timeout>PT{timeout_secs}S</tev:Timeout>
      <tev:MessageLimit>20</tev:MessageLimit>
    </tev:PullMessages>"#
    );

    let resp = soap_post(
        client,
        endpoint,
        "http://www.onvif.org/ver10/events/wsdl/PullPointSubscription/PullMessagesRequest",
        &auth,
        &body,
    )
    .await?;

    parse_events(&resp, &cam.id)
}

/// Renew the subscription. Call this periodically (e.g. every 30 min).
pub async fn renew(client: &reqwest::Client, endpoint: &str, cam: &CameraConfig) -> Result<()> {
    let auth = ws_security_header(&cam.username, &cam.password);

    let body = r#"<wsnt:Renew>
      <wsnt:TerminationTime>PT1H</wsnt:TerminationTime>
    </wsnt:Renew>"#;

    soap_post(
        client,
        endpoint,
        "http://docs.oasis-open.org/wsn/bw-2/SubscriptionManager/RenewRequest",
        &auth,
        body,
    )
    .await?;

    debug!("[{}] ONVIF subscription renewed", cam.id);
    Ok(())
}

// ── XML parsing ───────────────────────────────────────────────────────────────

fn parse_events(xml: &str, camera_id: &str) -> Result<Vec<OnvifEvent>> {
    let mut events: Vec<OnvifEvent> = Vec::new();
    let mut reader = Reader::from_str(xml);
    let mut current_topic: Option<String> = None;
    // Text of the <Topic> being read. quick-xml reports `&amp;` and friends as
    // events of their own, so one text can arrive in several pieces.
    let mut topic_text: Option<String> = None;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let local = local_name(&e.name());
                if local == "Topic" {
                    topic_text = Some(String::new());
                }
                // Look for SimpleItem with alarm state values
                if local == "SimpleItem" {
                    let name = attr_value(&e, "Name").unwrap_or_default();
                    let value = attr_value(&e, "Value").unwrap_or_default();
                    let is_active =
                        matches!(value.to_lowercase().as_str(), "true" | "1" | "active");

                    if matches!(
                        name.as_str(),
                        "IsMotion" | "State" | "IsInside" | "Value" | "IsAlert"
                    ) {
                        if let Some(topic) = &current_topic {
                            let is_trigger = TRIGGER_TOPICS.iter().any(|t| topic.contains(t));

                            if is_trigger {
                                events.push(OnvifEvent {
                                    topic: topic.clone(),
                                    is_active,
                                });
                            } else {
                                warn!(
                                    "[{camera_id}] Unknown ONVIF topic (not triggering): {topic}"
                                );
                            }
                        }
                    }
                }
            }
            Ok(Event::Text(e)) => {
                if let Some(text) = &mut topic_text {
                    text.push_str(&e.xml10_content());
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if let Some(text) = &mut topic_text {
                    push_ref(text, &e);
                }
            }
            Ok(Event::End(e)) if local_name(&e.name()) == "Topic" => {
                if let Some(text) = topic_text.take() {
                    current_topic = Some(text.trim().to_string());
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => bail!("XML parse error: {e}"),
            _ => {}
        }
    }

    Ok(events)
}

fn extract_text(xml: &str, tag: &str) -> Option<String> {
    let mut reader = Reader::from_str(xml);
    let mut text: Option<String> = None;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) if local_name(&e.name()) == tag => {
                text = Some(String::new());
            }
            Ok(Event::Text(e)) => {
                if let Some(text) = &mut text {
                    text.push_str(&e.xml10_content());
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if let Some(text) = &mut text {
                    push_ref(text, &e);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {
                // The text has ended. Skip an element with none and keep looking.
                if let Some(text) = text.take() {
                    let text = text.trim();
                    if !text.is_empty() {
                        return Some(text.to_string());
                    }
                }
            }
        }
    }
    None
}

/// Append what a reference (`&amp;`, `&#38;`) stands for. One we can't resolve is kept as written.
fn push_ref(text: &mut String, reference: &BytesRef) {
    match reference.resolve_char_ref() {
        Ok(Some(c)) => text.push(c),
        _ => match resolve_predefined_entity(reference) {
            Some(value) => text.push_str(value),
            None => {
                text.push('&');
                text.push_str(reference);
                text.push(';');
            }
        },
    }
}

fn local_name(name: &quick_xml::name::QName) -> String {
    name.local_name().as_ref().to_string()
}

fn attr_value(e: &quick_xml::events::BytesStart, key: &str) -> Option<String> {
    e.attributes()
        .flatten()
        .find(|a| a.key.local_name().as_ref() == key)
        .and_then(|a| a.normalized_value(XmlVersion::Implicit1_0).ok())
        .map(|v| v.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pull_messages_response(topic: &str, value: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"
            xmlns:wsnt="http://docs.oasis-open.org/wsn/b-2"
            xmlns:tt="http://www.onvif.org/ver10/schema">
  <s:Body>
    <wsnt:NotificationMessage>
      <wsnt:Topic>{topic}</wsnt:Topic>
      <wsnt:Message>
        <tt:Message>
          <tt:Data>
            <tt:SimpleItem Name="State" Value="{value}"/>
          </tt:Data>
        </tt:Message>
      </wsnt:Message>
    </wsnt:NotificationMessage>
  </s:Body>
</s:Envelope>"#
        )
    }

    #[test]
    fn parses_active_trigger_topic() {
        let xml = pull_messages_response("tns1:RuleEngine/MyRuleDetector/PeopleDetect", "true");
        let events = parse_events(&xml, "front_door").unwrap();
        assert_eq!(events.len(), 1);
        assert!(events[0].is_active);
        assert_eq!(
            events[0].topic,
            "tns1:RuleEngine/MyRuleDetector/PeopleDetect"
        );
    }

    #[test]
    fn parses_inactive_trigger_topic() {
        let xml = pull_messages_response("tns1:RuleEngine/MyRuleDetector/PeopleDetect", "false");
        let events = parse_events(&xml, "front_door").unwrap();
        assert_eq!(events.len(), 1);
        assert!(!events[0].is_active);
    }

    #[test]
    fn ignores_unknown_topic() {
        let xml = pull_messages_response("tns1:RuleEngine/CellMotionDetector/Motion", "true");
        let events = parse_events(&xml, "front_door").unwrap();
        assert!(events.is_empty());
    }

    #[test]
    fn extract_text_finds_address() {
        let xml = r#"<root><Address>http://192.168.1.1/sub</Address></root>"#;
        assert_eq!(
            extract_text(xml, "Address"),
            Some("http://192.168.1.1/sub".to_string())
        );
    }

    #[test]
    fn extract_text_missing_tag_returns_none() {
        let xml = r#"<root><Other>value</Other></root>"#;
        assert_eq!(extract_text(xml, "Address"), None);
    }

    // A subscription address with a query string: `&amp;` arrives as an event of its own.
    #[test]
    fn extract_text_joins_text_around_references() {
        let xml = r#"<r><a:Address>
          http://192.168.1.1/sub?Idx=1&amp;x=2&#38;y=3
        </a:Address></r>"#;
        assert_eq!(
            extract_text(xml, "Address"),
            Some("http://192.168.1.1/sub?Idx=1&x=2&y=3".to_string())
        );
    }

    #[test]
    fn extract_text_skips_an_empty_element() {
        let xml = r#"<r><Address/><Address></Address><Address>http://b</Address></r>"#;
        assert_eq!(extract_text(xml, "Address"), Some("http://b".to_string()));
    }

    #[test]
    fn topic_and_attributes_with_references_and_whitespace() {
        let xml = pull_messages_response("\n  tns1:A&amp;B/VehicleDetection \n", "&#116;rue");
        let events = parse_events(&xml, "cam").unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].topic, "tns1:A&B/VehicleDetection");
        assert!(events[0].is_active);
    }

    #[test]
    fn each_message_keeps_its_own_topic() {
        let one = pull_messages_response("tns1:RuleEngine/MyRuleDetector/PeopleDetect", "true");
        let two = pull_messages_response("tns1:RuleEngine/CellMotionDetector/Motion", "true");
        let body = |x: &str| x.split_once("?>").unwrap().1.to_string();
        let xml = format!("<all>{}{}</all>", body(&one), body(&two));
        let events = parse_events(&xml, "cam").unwrap();
        assert_eq!(events.len(), 1);
        assert!(events[0].topic.ends_with("PeopleDetect"));
    }

    #[test]
    fn broken_xml_is_an_error() {
        assert!(parse_events("<a><b></a>", "cam").is_err());
    }

    // WS-Security PasswordDigest = Base64(SHA1(nonce + created + password)).
    // Checked from the header's own fields, so a change in how the nonce, hash or base64 is
    // produced can't lock us out of the cameras unnoticed.
    #[test]
    fn digest_matches_the_header_fields() {
        let header = ws_security_header("user", "pw");
        let field = |tag: &str| extract_text(&header, tag).unwrap();
        let nonce = B64.decode(field("Nonce")).unwrap();
        assert_eq!(nonce.len(), 16);
        let mut h = Sha1::new();
        h.update(&nonce);
        h.update(field("Created").as_bytes());
        h.update(b"pw");
        assert_eq!(field("Password"), B64.encode(h.finalize()));
    }
}
