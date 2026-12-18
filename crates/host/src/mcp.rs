//! Mounted by Host's existing router and origin/identity middleware. The selected
//! Host's Harness is the only registry; there is no global MCP configuration.
use crate::{
    error::{blocking, blocking_json, json_response, ApiError},
    request_json::RequestJson,
    Host,
};
use aros_harness::aros_mcp::{McpReceipt, McpRequest, McpServerConfig, McpTaskInput};
use axum::{
    extract::{Path, Query, State},
    response::Response,
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;

pub fn routes() -> Router<Host> {
    Router::new()
        .route("/v1/mcp/packages", get(packages))
        .route("/v1/mcp/packages/activate", post(activate_package))
        .route("/v1/mcp/packages/disable", post(disable_package))
        .route("/v1/mcp/packages/unregister", post(unregister_package))
        .route("/v1/mcp/servers", get(servers).put(save))
        .route("/v1/mcp/servers/{id}/discover", post(discover))
        .route("/v1/mcp/servers/{id}/requests", post(request))
        .route(
            "/v1/mcp/servers/{id}/oauth",
            get(crate::mcp_oauth::status).delete(crate::mcp_oauth::clear),
        )
        .route(
            "/v1/mcp/servers/{id}/oauth/authorize",
            post(crate::mcp_oauth::authorize),
        )
        .route("/v1/mcp/oauth/launch", get(crate::mcp_oauth::launch))
        .route(
            "/v1/mcp/oauth/callback",
            get(crate::mcp_oauth::mcp_oauth_callback_page).post(crate::mcp_oauth::complete),
        )
        .route("/v1/mcp/invocations", get(list))
        .route("/v1/mcp/invocations/{id}", get(receipt))
        .route("/v1/mcp/invocations/{id}/poll", post(poll))
        .route("/v1/mcp/invocations/{id}/cancel", post(cancel))
        .route("/v1/mcp/invocations/{id}/input", post(input))
}
pub async fn packages(State(host): State<Host>) -> Result<Response, ApiError> {
    blocking_json(move || host.harness.mcp_packages()).await
}
pub async fn activate_package(
    State(host): State<Host>,
    Json(request): Json<aros_harness::aros_mcp::McpPackageRequest>,
) -> Result<Response, ApiError> {
    json_response(host.harness.start_mcp_package_activation(request).await?).await
}
pub async fn disable_package(
    State(host): State<Host>,
    Json(request): Json<aros_harness::aros_mcp::McpPackageRequest>,
) -> Result<Response, ApiError> {
    json_response(host.harness.disable_mcp_package(request, false).await?).await
}
pub async fn unregister_package(
    State(host): State<Host>,
    Json(request): Json<aros_harness::aros_mcp::McpPackageRequest>,
) -> Result<Response, ApiError> {
    json_response(host.harness.disable_mcp_package(request, true).await?).await
}
pub async fn servers(State(host): State<Host>) -> Result<Response, ApiError> {
    blocking_json(move || host.harness.mcp_servers()).await
}
pub async fn save(
    State(host): State<Host>,
    Json(config): Json<McpServerConfig>,
) -> Result<Response, ApiError> {
    blocking_json(move || host.harness.save_mcp_server(config)).await
}
pub async fn discover(
    State(host): State<Host>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    json_response(host.harness.discover_mcp(&id).await?).await
}
pub async fn request(
    State(host): State<Host>,
    Path(id): Path<String>,
    RequestJson(request): RequestJson<McpRequest>,
) -> Result<Response, ApiError> {
    if request.run_id.is_some() || request.tool_call_id.is_some() {
        return Err(ApiError::invalid(
            "direct MCP requests omit run_id/tool_call_id; Harness owns tool-call linkage",
        ));
    }
    json_response(host.harness.request_mcp(&id, request).await?).await
}
#[derive(Deserialize)]
pub struct ListQuery {
    server_id: Option<String>,
    limit: Option<usize>,
}
pub async fn list(
    State(host): State<Host>,
    Query(query): Query<ListQuery>,
) -> Result<Response, ApiError> {
    blocking_json(move || {
        host.harness
            .mcp_receipts(query.server_id.as_deref(), query.limit.unwrap_or(100))
    })
    .await
}
pub async fn receipt(
    State(host): State<Host>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    blocking_json(move || host.harness.mcp_receipt(&id)).await
}
async fn drive(host: &Host, receipt: &McpReceipt) {
    if let Some(id) = &receipt.run_id {
        let harness = host.harness.clone();
        let target = id.clone();
        match blocking(move || harness.run_control_state(&target)).await {
            Ok(state) if state.status == aros_protocol::RunStatus::Ready => host.drive(id.clone()),
            Ok(_) => {}
            Err(error) => {
                tracing::error!(run_id=%id,error=%error.1.message,"MCP receipt saved; Run wakeup failed")
            }
        }
    }
}
pub async fn poll(State(host): State<Host>, Path(id): Path<String>) -> Result<Response, ApiError> {
    let receipt = host.harness.poll_mcp(&id).await?;
    drive(&host, &receipt).await;
    json_response(receipt).await
}
pub async fn cancel(
    State(host): State<Host>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let receipt = host.harness.cancel_mcp(&id).await?;
    drive(&host, &receipt).await;
    json_response(receipt).await
}
pub async fn input(
    State(host): State<Host>,
    Path(id): Path<String>,
    RequestJson(input): RequestJson<McpTaskInput>,
) -> Result<Response, ApiError> {
    let receipt = host.harness.input_mcp(&id, input).await?;
    drive(&host, &receipt).await;
    json_response(receipt).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use aros_execution::LocalExecutor;
    use aros_harness::Harness;
    use axum::{
        body::{to_bytes, Body},
        http::{Request, StatusCode},
    };
    use serde_json::{json, Value};
    use std::{path::PathBuf, process::Command, sync::Arc};
    use tower::ServiceExt;

    async fn request(app: &Router, method: &str, path: &str, body: Value) -> Value {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        serde_json::from_slice(&body).unwrap()
    }

    #[tokio::test]
    async fn product_routes_activate_a_real_installed_package_and_return_native_tool_receipts() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        let workspace = root.join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let source = root.join("package");
        std::fs::create_dir(&source).unwrap();
        let fixture =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../mcp/tests/fixtures/server.py");
        let peer = std::fs::read_to_string(fixture).unwrap();
        std::fs::write(source.join("server.py"), format!(
            "import pathlib,time\nwhile not pathlib.Path({:?}).exists(): time.sleep(0.01)\n{peer}",
            workspace.join("connect").to_str().unwrap(),
        )).unwrap();
        let probe = Command::new(std::env::var_os("AROS_TEST_PYTHON").unwrap_or_else(|| "python3".into()))
            .args(["-c", "import sys; print(sys.executable)"]).output().unwrap();
        assert!(probe.status.success());
        let python = PathBuf::from(String::from_utf8(probe.stdout).unwrap().trim());
        std::fs::write(source.join("plugin.json"),json!({"name":"fixture","mcpServers":{"peer":{"command":"${RESEARCH_PYTHON}","args":["server.py","--state","${WORKSPACE_ROOT}/peer"],"env":{"PATH":""}}}}).to_string()).unwrap();
        let installed=Command::new(&python).args(["-c","import json,sys; from aros_extensions import ExtensionStore; s=ExtensionStore(sys.argv[1]); print(json.dumps(s.install(sys.argv[2],kind='plugin',name='fixture',operation_id='install-http'))); s.close()"])
            .arg(workspace.join("Extensions")).arg(source).env("PYTHONPATH",PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../extensions")).output().unwrap();
        assert!(
            installed.status.success(),
            "{}",
            String::from_utf8_lossy(&installed.stderr)
        );
        let installed: Value = serde_json::from_slice(&installed.stdout).unwrap();
        let executor = Arc::new(LocalExecutor::open(&workspace, root.join("execution")).unwrap());
        let harness = Harness::open(root.join("harness.sqlite"), executor.clone()).unwrap();
        let app = Host::new(harness.clone(), executor)
            .with_pdf_renderer(aros_execution::PdfRendererConfig {
                python: python.clone(), python_paths: vec![],
            }).unwrap().router();
        assert_eq!(
            request(&app, "GET", "/api/v1/mcp/servers", Value::Null).await,
            json!([])
        );
        let package = json!({"kind":"plugin","name":"fixture","revision":installed["revision"]});
        let accepted = tokio::time::timeout(std::time::Duration::from_secs(1), request(
            &app,
            "POST",
            "/api/v1/mcp/packages/activate",
            package.clone(),
        )).await.unwrap();
        assert_eq!(accepted["state"], "activating");
        let mut identified = package.clone();
        identified["command_id"] = json!("http-activate");
        for body in [package.clone(), identified.clone(), identified.clone()] {
            let joined = tokio::time::timeout(std::time::Duration::from_secs(1), request(
                &app, "POST", "/api/v1/mcp/packages/activate", body,
            )).await.unwrap();
            assert_eq!(joined["state"], "activating");
            assert_eq!(joined["server_ids"], accepted["server_ids"]);
        }
        std::fs::write(workspace.join("connect"), "").unwrap();
        let active = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let states = request(&app, "GET", "/api/v1/mcp/packages", Value::Null).await;
                if states[0]["state"] != "activating" { break states[0].clone(); }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        assert_eq!(active["state"], "active", "{active}");
        assert_eq!(request(&app, "POST", "/api/v1/mcp/packages/activate", identified).await, active);
        let discovery_count = std::fs::read_to_string(workspace.join("peer/requests.jsonl")).unwrap()
            .lines().filter(|line| serde_json::from_str::<Value>(line).unwrap()["method"] == "server/discover").count();
        assert_eq!(discovery_count, 1);
        let servers = request(&app, "GET", "/v1/mcp/servers", Value::Null).await;
        assert_eq!(servers[0]["command"], python.to_str().unwrap());
        assert_eq!(servers[0]["env"]["PATH"], "");
        let server = active["server_ids"][0].as_str().unwrap();
        let discovery = request(
            &app,
            "POST",
            &format!("/v1/mcp/servers/{server}/discover"),
            json!({}),
        )
        .await;
        assert_eq!(discovery["registered_tools"].as_array().unwrap().len(), 6);
        let catalog = request(&app, "GET", "/v1/capabilities", Value::Null).await;
        let names: Vec<_> = catalog["tools"].as_array().unwrap().iter()
            .map(|tool| tool["name"].as_str().unwrap()).collect();
        for name in ["read", "write", "edit", "list", "image", "shell", "job", "mcp"] {
            assert!(names.contains(&name));
        }
        for name in ["read_file", "write_file", "edit_file", "list_files", "read_image"] {
            assert!(!names.contains(&name));
        }
        assert!(discovery["registered_tools"].as_array().unwrap().iter()
            .all(|tool| !names.contains(&tool["name"].as_str().unwrap())));
        let receipt = request(
            &app,
            "POST",
            &format!("/api/v1/mcp/servers/{server}/requests"),
            json!({"invocation_id":"http-media","method":"tools/call","params":{"name":"media"}}),
        )
        .await;
        assert_eq!(receipt["status"], "completed");
        assert_eq!(receipt["result"]["content"][1]["type"], "image");
        assert_eq!(
            request(&app, "GET", "/v1/mcp/invocations/http-media", Value::Null).await,
            receipt
        );
        assert_eq!(
            request(&app, "POST", "/v1/mcp/packages/unregister", package).await["state"],
            "unregistered"
        );
        let capability = request(&app, "GET", "/v1/capabilities", Value::Null).await;
        assert_eq!(
            capability["tools"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|tool| tool["name"].as_str().unwrap().starts_with("mcp"))
                .count(),
            1
        );
        harness.shutdown().await.unwrap();
    }
}
