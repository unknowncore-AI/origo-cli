//! Read-only Git views; repository mutations use the ordinary execution tools.
use crate::{tools::{required_string,optional_u64,tool_value},HarnessError,Result};
use aros_execution::Workspace;
use aros_protocol::{ToolSpec,ToolCall,ToolResult};
use serde_json::{json,Value};

pub(crate) fn spec()->ToolSpec {
    ToolSpec{name:"git".into(),description:"Read Git status, diff or recent commits as structured state and bounded text. cwd and path are relative to the current directory or absolute within the research root. Use shell for Git mutations.".into(),input_schema:json!({"type":"object","properties":{
        "action":{"type":"string","enum":["status","diff","log"]},
        "cwd":{"type":"string","default":"."},"path":{"type":"string"},
        "staged":{"type":"boolean","default":false},"max_entries":{"type":"integer","minimum":1},
        "max_bytes":{"type":"integer","minimum":1,"default":65536}},"required":["action"],"additionalProperties":false})}
}
pub(crate) fn invoke(workspace:&Workspace,call:&ToolCall)->Result<ToolResult> {
    let args=&call.arguments;
    let cwd=args.get("cwd").map(|_|required_string(args,"cwd")).transpose()?.unwrap_or(".");
    let value:Value=match required_string(args,"action")? {
        "status"=>serde_json::to_value(workspace.git_status(cwd,optional_u64(args,"max_entries",200)?.min(10_000) as usize).map_err(execution)?)?,
        "log"=>serde_json::to_value(workspace.git_log(cwd,optional_u64(args,"max_entries",20)?.min(1_000) as usize).map_err(execution)?)?,
        "diff"=>{
            let staged=args.get("staged").map(|v|v.as_bool().ok_or_else(||HarnessError::InvalidRequest("staged must be boolean".into()))).transpose()?.unwrap_or(false);
            let path=args.get("path").map(|_|required_string(args,"path")).transpose()?;
            serde_json::to_value(workspace.git_diff(cwd,staged,path,optional_u64(args,"max_bytes",65536)?.min(4*1024*1024) as usize).map_err(execution)?)?
        }
        _=>return Err(HarnessError::InvalidRequest("git action must be status, diff or log".into())),
    };
    Ok(tool_value(call,value))
}
fn execution(e:aros_execution::ExecutionError)->HarnessError {HarnessError::Execution(e.to_string())}
