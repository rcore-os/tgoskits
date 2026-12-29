#!/bin/sh
# Shared by the interactive guest and the opt-in live regression.
configure_mimo() {
    model=$1
    endpoint=$2
    chat_dir=$3
    # Codex 0.115.0 predates this catalog. MiMo expects function-style patches.
    cat > "$CODEX_HOME/models.json" <<EOF
{"models": [{
  "slug": "$model", "display_name": "$model", "visibility": "list",
  "supported_in_api": true, "priority": 0, "input_modalities": ["text"],
  "default_reasoning_level": "low",
  "supported_reasoning_levels": [{"effort": "low", "description": "Low"}],
  "supports_reasoning_summaries": false, "support_verbosity": false,
  "shell_type": "shell_command", "apply_patch_tool_type": "function",
  "supports_parallel_tool_calls": false, "experimental_supported_tools": [],
  "truncation_policy": {"mode": "tokens", "limit": 10000},
  "base_instructions": "You are a coding assistant in a temporary working directory. Use local tools for requested file and compilation tasks, only in this directory. Do not access the network. Follow exact output constraints."
}]}
EOF
    cat > "$CODEX_HOME/config.toml" <<EOF
model_catalog_json = "$CODEX_HOME/models.json"
model = "$model"
model_provider = "live"
check_for_update_on_startup = false
web_search = "disabled"
disable_paste_burst = true
model_reasoning_effort = "low"
project_doc_max_bytes = 0
cli_auth_credentials_store = "file"
[analytics]
enabled = false
[feedback]
enabled = false
[otel]
metrics_exporter = "none"
[model_providers.live]
name = "MiMo"
base_url = "$endpoint"
wire_api = "responses"
requires_openai_auth = false
supports_websockets = false
request_max_retries = 0
stream_max_retries = 0
stream_idle_timeout_ms = 60000
[projects."$chat_dir"]
trust_level = "trusted"
[tui]
notifications = ["agent-turn-complete"]
notification_method = "osc9"
EOF
}
