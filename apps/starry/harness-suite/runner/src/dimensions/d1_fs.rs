//! D1_FS: write a multi-line file, read it, edit it, read it again.
//!
//! The mock scripts four tool rounds keyed by `request_index`; the real
//! assertion is the final bytes on disk, so a tool the harness reports as
//! failed does not by itself fail the dimension — the disk decides.

use crate::{
    adapter::manifest::AgentManifest,
    core::{
        assert::assert_file_bytes,
        dimension::{DimCtx, DimResult, Dimension},
    },
    dimensions::{append_session_output, json_input, tool_name},
    protocol::{MockReply, ModelRequest, ToolCall},
};

/// Content written in round 0 and replaced in round 2.
const CONTENT: &str = "你好";
/// Expected final content: the edit appends a newline.
const EDITED: &str = "你好\n";

pub struct D1Fs;

impl Dimension for D1Fs {
    fn id(&self) -> &'static str {
        "D1_FS"
    }

    fn required_tools(&self) -> &'static [&'static str] {
        &["write", "read", "edit"]
    }

    fn script(
        &self,
        manifest: &AgentManifest,
    ) -> Box<dyn FnMut(&ModelRequest) -> MockReply + Send> {
        let write = tool_name(manifest, "write");
        let read = tool_name(manifest, "read");
        let edit = tool_name(manifest, "edit");
        Box::new(move |request: &ModelRequest| match request.request_index {
            0 => MockReply::Tools(vec![ToolCall {
                id: "d1-1".into(),
                name: write.clone(),
                input_json: json_input(&[("path", "d1.txt"), ("content", CONTENT)]),
            }]),
            1 => MockReply::Tools(vec![ToolCall {
                id: "d1-2".into(),
                name: read.clone(),
                input_json: json_input(&[("path", "d1.txt")]),
            }]),
            2 => MockReply::Tools(vec![ToolCall {
                id: "d1-3".into(),
                name: edit.clone(),
                input_json: json_input(&[("path", "d1.txt"), ("old", CONTENT), ("new", EDITED)]),
            }]),
            3 => MockReply::Tools(vec![ToolCall {
                id: "d1-4".into(),
                name: read.clone(),
                input_json: json_input(&[("path", "d1.txt")]),
            }]),
            _ => MockReply::Text("d1 done".into()),
        })
    }

    fn run(&self, ctx: &mut DimCtx<'_>) -> DimResult {
        let outcome = match ctx.run_session("perform the D1 file workflow") {
            Ok(outcome) => outcome,
            Err(err) => return DimResult::fail(self.id(), err),
        };

        let path = ctx.workdir.join("d1.txt");
        let disk = assert_file_bytes(&path, EDITED.as_bytes());

        if outcome.success() {
            match disk {
                Ok(()) => DimResult::pass(
                    self.id(),
                    format!("{} contains exactly {:?}", path.display(), EDITED),
                ),
                Err(err) => DimResult::fail(self.id(), err),
            }
        } else {
            let mut detail = format!("agent exited with {:?}", outcome.exit_code);
            append_session_output(&mut detail, &outcome);
            if let Err(err) = disk {
                detail.push_str("; ");
                detail.push_str(&err);
            }
            DimResult::fail(self.id(), detail)
        }
    }
}
