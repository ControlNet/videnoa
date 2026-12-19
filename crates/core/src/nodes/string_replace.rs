use std::collections::HashMap;

use anyhow::{bail, Result};

use crate::node::{ExecutionContext, Node, PortDefinition};
use crate::types::{PortData, PortType};

/// Largest string a scalar string node may produce, matching the largest
/// response an `HttpRequest` reads.
pub(crate) const MAX_STRING_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

/// Bytes appended between two cancellation checks.
const CANCEL_CHECK_INTERVAL: usize = 64 * 1024;

/// A string built by appending pieces, which fails instead of growing past
/// [`MAX_STRING_OUTPUT_BYTES`] and returns promptly on cancellation.
pub(crate) struct BoundedString<'a> {
    text: String,
    node: &'static str,
    ctx: &'a ExecutionContext,
    since_check: usize,
}

impl<'a> BoundedString<'a> {
    pub(crate) fn new(node: &'static str, ctx: &'a ExecutionContext) -> Self {
        Self {
            text: String::new(),
            node,
            ctx,
            since_check: 0,
        }
    }

    pub(crate) fn push_str(&mut self, piece: &str) -> Result<()> {
        if piece.len() > MAX_STRING_OUTPUT_BYTES - self.text.len() {
            bail!(
                "{}: output would exceed {MAX_STRING_OUTPUT_BYTES} bytes",
                self.node
            );
        }
        self.text.push_str(piece);
        // Empty pieces count too, so a long run of them is still checked.
        self.since_check += piece.len() + 1;
        if self.since_check >= CANCEL_CHECK_INTERVAL {
            self.since_check = 0;
            self.ctx.check_cancelled()?;
        }
        Ok(())
    }

    pub(crate) fn into_string(self) -> String {
        self.text
    }
}

pub struct StringReplaceNode;

impl StringReplaceNode {
    pub fn new() -> Self {
        Self
    }
}

impl Default for StringReplaceNode {
    fn default() -> Self {
        Self::new()
    }
}

impl Node for StringReplaceNode {
    fn node_type(&self) -> &str {
        "StringReplace"
    }

    fn input_ports(&self) -> Vec<PortDefinition> {
        vec![
            PortDefinition {
                name: "input".to_string(),
                port_type: PortType::Str,
                required: true,
                default_value: None,
            },
            PortDefinition {
                name: "old".to_string(),
                port_type: PortType::Str,
                required: true,
                default_value: None,
            },
            PortDefinition {
                name: "new".to_string(),
                port_type: PortType::Str,
                required: true,
                default_value: None,
            },
        ]
    }

    fn output_ports(&self) -> Vec<PortDefinition> {
        vec![PortDefinition {
            name: "output".to_string(),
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
        let input = match inputs.get("input") {
            Some(PortData::Str(v)) => v,
            _ => bail!("StringReplace requires input port 'input' of type Str"),
        };
        let old = match inputs.get("old") {
            Some(PortData::Str(v)) => v,
            _ => bail!("StringReplace requires input port 'old' of type Str"),
        };
        let new = match inputs.get("new") {
            Some(PortData::Str(v)) => v,
            _ => bail!("StringReplace requires input port 'new' of type Str"),
        };

        ctx.check_cancelled()?;
        // The same matches as `str::replace`: an empty `old` matches at every
        // character boundary, so a short input can grow by `new` per byte.
        let mut output = BoundedString::new("StringReplace", ctx);
        let mut last_end = 0;
        for (start, matched) in input.match_indices(old.as_str()) {
            output.push_str(&input[last_end..start])?;
            output.push_str(new)?;
            last_end = start + matched.len();
        }
        output.push_str(&input[last_end..])?;

        Ok(HashMap::from([(
            "output".to_string(),
            PortData::Str(output.into_string()),
        )]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_string_replace_contract() {
        let node = StringReplaceNode::new();
        assert_eq!(node.node_type(), "StringReplace");

        let inputs = node.input_ports();
        assert_eq!(inputs.len(), 3);
        assert_eq!(inputs[0].name, "input");
        assert_eq!(inputs[0].port_type, PortType::Str);
        assert_eq!(inputs[1].name, "old");
        assert_eq!(inputs[1].port_type, PortType::Str);
        assert_eq!(inputs[2].name, "new");
        assert_eq!(inputs[2].port_type, PortType::Str);

        let outputs = node.output_ports();
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].name, "output");
        assert_eq!(outputs[0].port_type, PortType::Str);
    }

    #[test]
    fn test_string_replace_replaces_all_occurrences() {
        let mut node = StringReplaceNode::new();
        let inputs = HashMap::from([
            ("input".to_string(), PortData::Str("aa-bb-aa".to_string())),
            ("old".to_string(), PortData::Str("aa".to_string())),
            ("new".to_string(), PortData::Str("cc".to_string())),
        ]);

        let outputs = node
            .execute(&inputs, &ExecutionContext::default())
            .expect("StringReplace execution");

        match outputs.get("output") {
            Some(PortData::Str(v)) => assert_eq!(v, "cc-bb-cc"),
            _ => panic!("expected Str output on 'output'"),
        }
    }

    #[test]
    fn test_string_replace_missing_required_input_fails_fast() {
        let mut node = StringReplaceNode::new();
        let inputs = HashMap::from([
            ("input".to_string(), PortData::Str("abc".to_string())),
            ("old".to_string(), PortData::Str("a".to_string())),
        ]);

        let err = match node.execute(&inputs, &ExecutionContext::default()) {
            Ok(_) => panic!("missing 'new' should fail"),
            Err(err) => err,
        };

        assert_eq!(
            err.to_string(),
            "StringReplace requires input port 'new' of type Str"
        );
    }

    #[test]
    fn test_string_replace_wrong_input_type_fails_fast() {
        let mut node = StringReplaceNode::new();
        let inputs = HashMap::from([
            ("input".to_string(), PortData::Str("abc".to_string())),
            ("old".to_string(), PortData::Int(1)),
            ("new".to_string(), PortData::Str("x".to_string())),
        ]);

        let err = match node.execute(&inputs, &ExecutionContext::default()) {
            Ok(_) => panic!("non-Str 'old' should fail"),
            Err(err) => err,
        };

        assert_eq!(
            err.to_string(),
            "StringReplace requires input port 'old' of type Str"
        );
    }

    fn replace(input: &str, old: &str, new: &str, ctx: &ExecutionContext) -> Result<String> {
        let inputs = HashMap::from([
            ("input".to_string(), PortData::Str(input.to_string())),
            ("old".to_string(), PortData::Str(old.to_string())),
            ("new".to_string(), PortData::Str(new.to_string())),
        ]);
        match StringReplaceNode::new()
            .execute(&inputs, ctx)?
            .remove("output")
        {
            Some(PortData::Str(value)) => Ok(value),
            _ => panic!("expected Str output on 'output'"),
        }
    }

    #[test]
    fn test_string_replace_matches_std_replace() {
        let ctx = ExecutionContext::default();
        for (input, old, new) in [
            ("", "", "x"),
            ("abc", "", "-"),
            ("héllo", "", "|"),
            ("aaaa", "aa", "b"),
            ("abc", "z", "y"),
            ("abcabc", "abc", ""),
        ] {
            assert_eq!(
                replace(input, old, new, &ctx).unwrap(),
                input.replace(old, new),
                "{input:?} {old:?} {new:?}"
            );
        }
    }

    #[test]
    fn test_string_replace_output_above_the_limit_is_rejected() {
        let ctx = ExecutionContext::default();
        // An empty `old` inserts `new` at all 4097 boundaries: 4097 * 4 KiB.
        let input = "a".repeat(4096);
        let new = "b".repeat(4096);
        let err = replace(&input, "", &new, &ctx).expect_err("output above 16 MiB");
        assert!(err.to_string().contains("exceed 16777216 bytes"), "{err}");

        let limit = "c".repeat(MAX_STRING_OUTPUT_BYTES);
        assert_eq!(
            replace(&limit, "x", "y", &ctx).unwrap().len(),
            MAX_STRING_OUTPUT_BYTES
        );
    }

    #[test]
    fn test_string_replace_stops_when_cancelled() {
        let (cancel, rx) = tokio::sync::watch::channel(false);
        let ctx = ExecutionContext {
            cancellation: Some(rx),
            ..ExecutionContext::default()
        };
        replace("abc", "b", "x", &ctx).unwrap();
        cancel.send(true).unwrap();
        let err = replace(&"a".repeat(1 << 20), "a", "bb", &ctx).expect_err("cancelled");
        assert!(crate::node::is_cancellation(&err), "{err:#}");
    }
}
