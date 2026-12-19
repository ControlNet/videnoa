use std::collections::HashMap;

use anyhow::{bail, Result};

use crate::node::{ExecutionContext, Node, PortDefinition};
use crate::nodes::string_replace::BoundedString;
use crate::types::{PortData, PortType};

pub struct StringTemplateNode {
    num_input: usize,
}

impl StringTemplateNode {
    pub fn new() -> Self {
        Self { num_input: 0 }
    }

    /// Every input becomes a port when the node is created, so a huge count
    /// would exhaust memory before any limit on jobs applies.
    pub const MAX_NUM_INPUT: usize = 64;

    pub fn from_params(params: &HashMap<String, serde_json::Value>) -> Result<Self> {
        let num_input = match params.get("num_input").and_then(serde_json::Value::as_i64) {
            Some(value) => Self::parse_num_input(value.max(0))?,
            None => 0,
        };

        Ok(Self { num_input })
    }

    fn parse_num_input(value: i64) -> Result<usize> {
        if value < 0 {
            bail!("StringTemplate: num_input must be >= 0, got {value}");
        }
        match usize::try_from(value) {
            Ok(count) if count <= Self::MAX_NUM_INPUT => Ok(count),
            _ => bail!(
                "StringTemplate: num_input must be at most {}, got {value}",
                Self::MAX_NUM_INPUT
            ),
        }
    }
}

impl Default for StringTemplateNode {
    fn default() -> Self {
        Self::new()
    }
}

impl Node for StringTemplateNode {
    fn node_type(&self) -> &str {
        "StringTemplate"
    }

    /// The editor keeps `strN` values when `num_input` is lowered, so a saved
    /// workflow can hold values for inputs that no longer exist.
    fn accepts_config_param(&self, key: &str) -> bool {
        key.strip_prefix("str")
            .is_some_and(|index| !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit()))
    }

    fn input_ports(&self) -> Vec<PortDefinition> {
        let mut ports = vec![
            PortDefinition {
                name: "num_input".to_string(),
                port_type: PortType::Int,
                required: false,
                default_value: Some(serde_json::json!(self.num_input as i64)),
            },
            PortDefinition {
                name: "template".to_string(),
                port_type: PortType::Str,
                required: false,
                default_value: Some(serde_json::json!("")),
            },
            PortDefinition {
                name: "strict".to_string(),
                port_type: PortType::Bool,
                required: false,
                default_value: Some(serde_json::json!(true)),
            },
        ];

        for idx in 0..self.num_input {
            ports.push(PortDefinition {
                name: format!("str{idx}"),
                port_type: PortType::Str,
                required: false,
                default_value: None,
            });
        }

        ports
    }

    fn output_ports(&self) -> Vec<PortDefinition> {
        vec![PortDefinition {
            name: "value".to_string(),
            port_type: PortType::Str,
            required: true,
            default_value: None,
        }]
    }

    fn execute(
        &mut self,
        inputs: &HashMap<String, PortData>,
        ctx: &ExecutionContext,
    ) -> Result<HashMap<String, PortData>> {
        let num_input = match inputs.get("num_input") {
            Some(PortData::Int(v)) => Self::parse_num_input(*v)?,
            Some(_) => bail!("StringTemplate: input 'num_input' must be Int"),
            None => self.num_input,
        };
        self.num_input = num_input;

        let template = match inputs.get("template") {
            Some(PortData::Str(value)) => value.as_str(),
            Some(_) => bail!("StringTemplate: input 'template' must be Str"),
            None => "",
        };

        let strict = match inputs.get("strict") {
            Some(PortData::Bool(value)) => *value,
            Some(_) => bail!("StringTemplate: input 'strict' must be Bool"),
            None => true,
        };

        ctx.check_cancelled()?;
        let rendered = render_template_v1(template, inputs, num_input, strict, ctx)?;

        Ok(HashMap::from([(
            "value".to_string(),
            PortData::Str(rendered),
        )]))
    }
}

fn render_template_v1(
    template: &str,
    inputs: &HashMap<String, PortData>,
    num_input: usize,
    strict: bool,
    ctx: &ExecutionContext,
) -> Result<String> {
    let mut result = BoundedString::new("StringTemplate", ctx);
    let bytes = template.as_bytes();
    let mut next_open = NextByte::new(b'{');
    let mut next_close = NextByte::new(b'}');
    let mut cursor = 0;

    while cursor < bytes.len() {
        let Some(open) = next_open.at_or_after(bytes, cursor) else {
            result.push_str(&template[cursor..])?;
            break;
        };
        result.push_str(&template[cursor..open])?;
        cursor = open;

        // Without a `}` after it, this `{` and the rest are literal text.
        let Some(end) = next_close.at_or_after(bytes, cursor + 1) else {
            result.push_str(&template[cursor..])?;
            break;
        };

        // Another `{` opens before this one closes, as in a JSON body
        // like `{"file": "{str0}"}`: this `{` is literal text.
        if next_open
            .at_or_after(bytes, cursor + 1)
            .is_some_and(|inner| inner < end)
        {
            result.push_str("{")?;
            cursor += 1;
            continue;
        }

        let token = &template[cursor + 1..end];
        if let Some(index) = parse_placeholder_index(token) {
            let port_name = format!("str{index}");

            if index >= num_input {
                if strict {
                    bail!(
                        "StringTemplate: unknown placeholder '{{{}}}' for num_input={}",
                        port_name,
                        num_input
                    );
                }
                result.push_str(&template[cursor..=end])?;
                cursor = end + 1;
                continue;
            }

            match inputs.get(&port_name) {
                Some(PortData::Str(value)) => result.push_str(value)?,
                Some(_) => bail!(
                    "StringTemplate: placeholder '{{{}}}' expects Str input",
                    port_name
                ),
                None if strict => {
                    bail!(
                        "StringTemplate: missing value for placeholder '{{{}}}'",
                        port_name
                    )
                }
                None => result.push_str(&template[cursor..=end])?,
            }

            cursor = end + 1;
            continue;
        }

        if strict {
            bail!("StringTemplate: unknown placeholder '{{{token}}}'");
        }
        result.push_str(&template[cursor..=end])?;
        cursor = end + 1;
    }

    Ok(result.into_string())
}

/// Finds the next occurrence of an ASCII byte for positions that never move
/// backwards, scanning each byte of the template at most once.
struct NextByte {
    byte: u8,
    /// The last answer: `Some(None)` once no occurrence is left.
    found: Option<Option<usize>>,
}

impl NextByte {
    fn new(byte: u8) -> Self {
        Self { byte, found: None }
    }

    fn at_or_after(&mut self, bytes: &[u8], from: usize) -> Option<usize> {
        match self.found {
            Some(None) => return None,
            Some(Some(position)) if position >= from => return Some(position),
            _ => {}
        }
        let found = bytes
            .get(from..)
            .and_then(|rest| rest.iter().position(|&byte| byte == self.byte))
            .map(|offset| from + offset);
        self.found = Some(found);
        found
    }
}

fn parse_placeholder_index(token: &str) -> Option<usize> {
    let suffix = token.strip_prefix("str")?;
    if suffix.is_empty() || !suffix.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }

    suffix.parse::<usize>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_num_input_port_generation_from_params() {
        let mut params = HashMap::new();
        params.insert("num_input".to_string(), serde_json::json!(3));

        let node = StringTemplateNode::from_params(&params).unwrap();
        let ports = node.input_ports();

        assert_eq!(ports[0].name, "num_input");
        assert_eq!(ports[0].port_type, PortType::Int);
        assert_eq!(ports[1].name, "template");
        assert_eq!(ports[1].port_type, PortType::Str);
        assert_eq!(ports[2].name, "strict");
        assert_eq!(ports[2].port_type, PortType::Bool);

        let dynamic: Vec<&str> = ports[3..].iter().map(|p| p.name.as_str()).collect();
        assert_eq!(dynamic, vec!["str0", "str1", "str2"]);
    }

    #[test]
    fn test_num_input_above_the_limit_is_rejected() {
        let params = HashMap::from([(
            "num_input".to_string(),
            serde_json::json!(StringTemplateNode::MAX_NUM_INPUT as i64 + 1),
        )]);
        let error = StringTemplateNode::from_params(&params).err().unwrap();
        assert!(error.to_string().contains("at most 64"), "{error}");

        let params = HashMap::from([("num_input".to_string(), serde_json::json!(i64::MAX))]);
        assert!(StringTemplateNode::from_params(&params).is_err());

        let mut node = StringTemplateNode::new();
        let inputs = HashMap::from([("num_input".to_string(), PortData::Int(1_000_000))]);
        assert!(node.execute(&inputs, &ExecutionContext::default()).is_err());
    }

    #[test]
    fn test_successful_render_with_str1_placeholder() {
        let mut node = StringTemplateNode::new();
        let ctx = ExecutionContext::default();
        let mut inputs = HashMap::new();
        inputs.insert("num_input".to_string(), PortData::Int(2));
        inputs.insert(
            "template".to_string(),
            PortData::Str("a {str1} b".to_string()),
        );
        inputs.insert("strict".to_string(), PortData::Bool(true));
        inputs.insert("str1".to_string(), PortData::Str("X".to_string()));

        let outputs = node.execute(&inputs, &ctx).unwrap();
        match outputs.get("value") {
            Some(PortData::Str(value)) => assert_eq!(value, "a X b"),
            _ => panic!("expected rendered string output"),
        }

        let port_names: Vec<String> = node.input_ports().into_iter().map(|p| p.name).collect();
        assert!(port_names.contains(&"str0".to_string()));
        assert!(port_names.contains(&"str1".to_string()));
    }

    #[test]
    fn test_strict_mode_errors_on_unknown_placeholder() {
        let mut node = StringTemplateNode::new();
        let ctx = ExecutionContext::default();
        let mut inputs = HashMap::new();
        inputs.insert("num_input".to_string(), PortData::Int(1));
        inputs.insert(
            "template".to_string(),
            PortData::Str("a {str9} b".to_string()),
        );
        inputs.insert("strict".to_string(), PortData::Bool(true));

        let err = match node.execute(&inputs, &ctx) {
            Ok(_) => panic!("strict mode must fail"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("unknown placeholder"));
        assert!(err.to_string().contains("{str9}"));
    }

    #[test]
    fn test_non_strict_mode_keeps_unknown_placeholder_unchanged() {
        let mut node = StringTemplateNode::new();
        let ctx = ExecutionContext::default();
        let mut inputs = HashMap::new();
        inputs.insert("num_input".to_string(), PortData::Int(1));
        inputs.insert(
            "template".to_string(),
            PortData::Str("a {str9} {x} b".to_string()),
        );
        inputs.insert("strict".to_string(), PortData::Bool(false));

        let outputs = node.execute(&inputs, &ctx).unwrap();
        match outputs.get("value") {
            Some(PortData::Str(value)) => assert_eq!(value, "a {str9} {x} b"),
            _ => panic!("expected rendered string output"),
        }
    }

    #[test]
    fn test_strict_mode_errors_on_missing_placeholder_value() {
        let mut node = StringTemplateNode::new();
        let ctx = ExecutionContext::default();
        let mut inputs = HashMap::new();
        inputs.insert("num_input".to_string(), PortData::Int(2));
        inputs.insert(
            "template".to_string(),
            PortData::Str("prefix-{str0}-{str1}".to_string()),
        );
        inputs.insert("strict".to_string(), PortData::Bool(true));
        inputs.insert("str0".to_string(), PortData::Str("A".to_string()));

        let err = match node.execute(&inputs, &ctx) {
            Ok(_) => panic!("strict mode should fail when placeholder value is missing"),
            Err(err) => err,
        };
        assert_eq!(
            err.to_string(),
            "StringTemplate: missing value for placeholder '{str1}'"
        );
    }

    #[test]
    fn test_non_strict_mode_keeps_missing_placeholder_value_unchanged() {
        let mut node = StringTemplateNode::new();
        let ctx = ExecutionContext::default();
        let mut inputs = HashMap::new();
        inputs.insert("num_input".to_string(), PortData::Int(2));
        inputs.insert(
            "template".to_string(),
            PortData::Str("prefix-{str0}-{str1}".to_string()),
        );
        inputs.insert("strict".to_string(), PortData::Bool(false));
        inputs.insert("str0".to_string(), PortData::Str("A".to_string()));

        let outputs = node
            .execute(&inputs, &ctx)
            .expect("non-strict mode should keep unresolved token");
        match outputs.get("value") {
            Some(PortData::Str(value)) => assert_eq!(value, "prefix-A-{str1}"),
            _ => panic!("expected rendered string output"),
        }
    }

    #[test]
    fn test_placeholder_inside_literal_braces_is_substituted() {
        for strict in [true, false] {
            let mut node = StringTemplateNode::new();
            let inputs = HashMap::from([
                ("num_input".to_string(), PortData::Int(1)),
                (
                    "template".to_string(),
                    PortData::Str(r#"{"file": "{str0}"}"#.to_string()),
                ),
                ("strict".to_string(), PortData::Bool(strict)),
                ("str0".to_string(), PortData::Str("a.mkv".to_string())),
            ]);

            let outputs = node
                .execute(&inputs, &ExecutionContext::default())
                .expect("a JSON body with a placeholder should render");
            match outputs.get("value") {
                Some(PortData::Str(value)) => assert_eq!(value, r#"{"file": "a.mkv"}"#),
                _ => panic!("expected rendered string output"),
            }
        }
    }

    #[test]
    fn test_execute_rejects_invalid_num_input_type() {
        let mut node = StringTemplateNode::new();
        let ctx = ExecutionContext::default();
        let mut inputs = HashMap::new();
        inputs.insert("num_input".to_string(), PortData::Str("2".to_string()));
        inputs.insert("template".to_string(), PortData::Str("{str0}".to_string()));

        let err = match node.execute(&inputs, &ctx) {
            Ok(_) => panic!("num_input must be an Int input"),
            Err(err) => err,
        };
        assert_eq!(
            err.to_string(),
            "StringTemplate: input 'num_input' must be Int"
        );
    }

    fn render(template: &str, value: &str, ctx: &ExecutionContext) -> Result<String> {
        let mut node = StringTemplateNode::new();
        let inputs = HashMap::from([
            ("num_input".to_string(), PortData::Int(1)),
            ("template".to_string(), PortData::Str(template.to_string())),
            ("strict".to_string(), PortData::Bool(false)),
            ("str0".to_string(), PortData::Str(value.to_string())),
        ]);
        match node.execute(&inputs, ctx)?.remove("value") {
            Some(PortData::Str(value)) => Ok(value),
            _ => panic!("expected Str output on 'value'"),
        }
    }

    #[test]
    fn test_expansion_above_the_output_limit_is_rejected() {
        // 4096 placeholders of a 4 KiB value expand to 16 MiB plus the rest.
        let template = format!("x{}", "{str0}".repeat(4096));
        let value = "v".repeat(4096);
        let err = render(&template, &value, &ExecutionContext::default())
            .expect_err("output above 16 MiB");
        assert!(err.to_string().contains("exceed 16777216 bytes"), "{err}");
    }

    #[test]
    fn test_unclosed_and_nested_braces_render_in_linear_time() {
        let ctx = ExecutionContext::default();
        // Each `{` used to rescan the rest of the template for its `}`.
        let opens = "{".repeat(1 << 20);
        assert_eq!(render(&opens, "v", &ctx).unwrap(), opens);
        let nested = format!("{opens}{{str0}}");
        assert_eq!(render(&nested, "v", &ctx).unwrap(), format!("{opens}v"));
        assert_eq!(
            render("a{b}{str0}{{str0}}c{", "v", &ctx).unwrap(),
            "a{b}v{v}c{"
        );
    }

    #[test]
    fn test_large_expansion_stops_when_cancelled() {
        let (cancel, rx) = tokio::sync::watch::channel(false);
        let ctx = ExecutionContext {
            cancellation: Some(rx),
            ..ExecutionContext::default()
        };
        assert_eq!(render("{str0}", "v", &ctx).unwrap(), "v");
        cancel.send(true).unwrap();
        let err = render(&"{str0}".repeat(1024), &"v".repeat(1024), &ctx).expect_err("cancelled");
        assert!(crate::node::is_cancellation(&err), "{err:#}");
    }
}
