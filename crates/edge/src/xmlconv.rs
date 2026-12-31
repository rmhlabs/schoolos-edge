//! Minimal XML → `serde_json::Value` conversion.
//!
//! ISAPI answers JSON when asked (`?format=json`), but a few endpoints — and
//! the SADP discovery probe — only speak XML. The mapping mirrors the shape
//! ISAPI itself produces in JSON mode: attributes become `"@name"` members,
//! repeated sibling elements become arrays, text-only elements become
//! strings, mixed content lands under `"#text"`.

use quick_xml::Reader;
use quick_xml::events::Event;
use serde_json::{Map, Value};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum XmlError {
    #[error("xml: {0}")]
    Parse(String),
}

/// Convert an XML document to a `Value` shaped `{rootName: {…}}`.
pub fn xml_to_value(bytes: &[u8]) -> Result<Value, XmlError> {
    let text = String::from_utf8_lossy(bytes);
    let mut reader = Reader::from_str(text.trim());
    reader.config_mut().trim_text(true);

    let mut stack: Vec<(String, Node)> = Vec::new();
    let mut root: Option<(String, Value)> = None;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = decode(e.name().as_ref());
                let mut node = Node::default();
                for attr in e.attributes().flatten() {
                    node.attrs.insert(
                        format!("@{}", decode(attr.key.as_ref())),
                        Value::String(decode(&attr.value)),
                    );
                }
                stack.push((name, node));
            }
            Ok(Event::Empty(e)) => {
                let name = decode(e.name().as_ref());
                let mut node = Node::default();
                for attr in e.attributes().flatten() {
                    node.attrs.insert(
                        format!("@{}", decode(attr.key.as_ref())),
                        Value::String(decode(&attr.value)),
                    );
                }
                push_child(&mut stack, name, node.finish());
            }
            Ok(Event::Text(e)) => {
                if let Some((_, node)) = stack.last_mut() {
                    node.text.push_str(&decode(e.as_ref()));
                }
            }
            Ok(Event::CData(e)) => {
                if let Some((_, node)) = stack.last_mut() {
                    node.text.push_str(&decode(e.as_ref()));
                }
            }
            Ok(Event::End(_e)) => {
                if let Some((name, node)) = stack.pop() {
                    let value = node.finish();
                    if stack.is_empty() {
                        root = Some((name, value));
                    } else {
                        push_child_named(&mut stack, name, value);
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(XmlError::Parse(e.to_string())),
            _ => {}
        }
    }

    match root {
        Some((name, value)) => {
            let mut map = Map::new();
            map.insert(name, value);
            Ok(Value::Object(map))
        }
        None => Ok(Value::Null),
    }
}

/// An in-progress element: attributes, a map of children (single → Value,
/// repeated → Array) and gathered text.
#[derive(Default)]
struct Node {
    attrs: Map<String, Value>,
    children: Map<String, Value>,
    text: String,
}

impl Node {
    fn finish(self) -> Value {
        let mut object = self.attrs;
        for (key, value) in self.children {
            object.insert(key, value);
        }
        let text = self.text.trim();
        if object.is_empty() {
            return Value::String(text.to_string());
        }
        if !text.is_empty() {
            object.insert("#text".into(), Value::String(text.to_string()));
        }
        Value::Object(object)
    }
}

fn push_child(stack: &mut [(String, Node)], name: String, value: Value) {
    if stack.is_empty() {
        return;
    }
    push_child_named(stack, name, value);
}

fn push_child_named(stack: &mut [(String, Node)], name: String, value: Value) {
    if let Some((_, node)) = stack.last_mut() {
        match node.children.get_mut(&name) {
            Some(existing) => match existing {
                Value::Array(items) => items.push(value),
                _ => {
                    let first = existing.take();
                    *existing = Value::Array(vec![first, value]);
                }
            },
            None => {
                node.children.insert(name, value);
            }
        }
    }
}

fn decode<T: AsRef<str>>(value: T) -> String {
    value.as_ref().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn converts_attributes_text_and_repeated_elements() {
        let xml = br#"<?xml version="1.0"?>
        <HttpHostNotificationList version="2.0" xmlns="http://www.isapi.org/ver20/XMLSchema">
          <HttpHostNotification>
            <id>1</id><url>http://192.168.1.5:9170/push/d1</url>
            <protocolType>HTTP</protocolType>
          </HttpHostNotification>
          <HttpHostNotification>
            <id>2</id><url/><protocolType>HTTP</protocolType>
          </HttpHostNotification>
          <SubscribeEventCap><heartbeat min="5" max="100"/></SubscribeEventCap>
        </HttpHostNotificationList>"#;
        let value = xml_to_value(xml).unwrap();
        let list = &value["HttpHostNotificationList"];
        assert_eq!(list["@version"], "2.0");
        let hosts = list["HttpHostNotification"].as_array().unwrap();
        assert_eq!(hosts[0]["id"], "1");
        assert_eq!(hosts[1]["url"], "");
        assert_eq!(list["SubscribeEventCap"]["heartbeat"]["@max"], "100");
    }

    #[test]
    fn leaf_element_becomes_a_string() {
        let value = xml_to_value(br#"<DeviceInfo><model>DS-K1T804AMF</model></DeviceInfo>"#).unwrap();
        assert_eq!(value, json!({"DeviceInfo": {"model": "DS-K1T804AMF"}}));
    }
}
