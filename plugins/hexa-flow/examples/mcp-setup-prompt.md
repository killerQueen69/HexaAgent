# HexaFlow LLM Rule Authoring — Setup & Usage Prompt (CLI First, MCP Fallback)

Copy and paste the prompt below into your LLM or coding agent (Antigravity, Claude Code, Cursor, Codex, Claude Desktop, etc.) to configure HexaFlow rule authoring for your OS.

Always tries the **one-shot CLI** (`hexa-flow cli <tool> [json]`, zero idle background process) first; only installs and uses the **`hexa-flowMCP`** stdio MCP server if CLI execution fails or shell access is unavailable.

---

```text
Set up HexaFlow rule authoring on this machine, then follow the usage workflow below whenever I ask you to create or edit file automation rules.

## 1. Locate the HexaFlow binary (cross-platform)

Detect my OS and locate the installed HexaFlow plugin binary:
- macOS:   ~/Library/Application Support/HexaAgent/plugins/hexaflow/hexa-flow
- Windows: %LOCALAPPDATA%\HexaAgent\plugins\hexaflow\hexa-flow.exe
- Linux:   ${XDG_CONFIG_HOME:-$HOME/.config}/HexaAgent/plugins/hexaflow/hexa-flow
(If the binary is not at the default path, ask me where HexaAgent/HexaFlow is installed.)

## 2. Transport selection — ALWAYS use CLI first, fallback to MCP only if CLI fails

### Primary — One-shot CLI (always use this first)
Do NOT install the MCP server if the CLI works. Run tools on demand (each call exits immediately with zero idle background process):
  "<BINARY>" cli list
  "<BINARY>" cli get_schema
  "<BINARY>" cli get_config
  "<BINARY>" cli <tool_name> '<JSON_ARGS>'
  # Or pass JSON on stdin for complex payloads:
  echo '<JSON_ARGS>' | "<BINARY>" cli <tool_name> -

Test by running `"<BINARY>" cli get_schema`.
- If it succeeds: use `hexa-flow cli` for all rule authoring and skip the MCP fallback below.
- If it returns "HexaFlow MCP is disabled in HexaFlow Settings": tell me to enable "Enable MCP server (LLM rule authoring)" in HexaFlow → Settings, then re-test the CLI (still no MCP install needed).

### Fallback — Install `hexa-flowMCP` MCP server (ONLY if CLI fails or you have no shell access)
Only if you cannot run shell commands or the CLI fails to execute, register an MCP stdio server named `hexa-flowMCP` using that absolute binary path and args `["--mcp"]`:
- JSON MCP clients (Claude Desktop, Cursor, Antigravity, etc.):
  {
    "mcpServers": {
      "hexa-flowMCP": {
        "command": "<ABSOLUTE_PATH_TO_HEXA_FLOW_BINARY>",
        "args": ["--mcp"]
      }
    }
  }
- Claude Code CLI:
  claude mcp add hexa-flowMCP -- "<ABSOLUTE_PATH_TO_HEXA_FLOW_BINARY>" --mcp
- Codex CLI (~/.codex/config.toml):
  [mcp_servers.hexa-flowMCP]
  command = "<ABSOLUTE_PATH_TO_HEXA_FLOW_BINARY>"
  args = ["--mcp"]

Confirm `hexa-flowMCP` connects and responds to `get_schema`. If it returns "HexaFlow MCP is disabled in HexaFlow Settings", tell me to enable "Enable MCP server (LLM rule authoring)" in HexaFlow → Settings.

## 3. How to create or edit HexaFlow rules

Available tools: `get_schema`, `get_config`, `upsert_folder`, `delete_folder`, `upsert_rule`, `delete_rule`, `dry_run`.

Follow this workflow when I describe a rule in plain text:
1. Call `get_schema` and `get_config` first to see exact condition/action fields, template tokens (`{downloads}`, `{documents}`, `{ym}`, `{name}`, `{stem}`, `{ext}`, `{media_path}`, `{1}`..`{9}`), current OS, and existing watched folders/rules.
2. Use portable path templates (`{downloads}`, `{desktop}`, `{documents}`, etc.) and never use macOS-only actions (`install_mac_dmg`) on Windows or Linux.
3. If the target folder is not watched yet, create it with `upsert_folder`.
4. Test the candidate rule with `dry_run` (using `sample_paths` and/or real watched folders) before saving, and verify expected matches and destinations.
5. Save with `upsert_rule`. Prefer `move_to_trash` over `delete`. If a rule uses `delete` or `run_script`, it is saved disabled by default — show me the dry-run result and ask for my explicit confirmation before calling `upsert_rule` with `confirm_unsafe: true`.
6. Changes hot-reload automatically in the running HexaFlow plugin. Summarize the saved rule and dry-run matches concisely.
```
