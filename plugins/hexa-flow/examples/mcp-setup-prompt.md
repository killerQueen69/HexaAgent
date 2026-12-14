# HexaFlow MCP — Global Setup & Usage Prompt

Copy and paste the prompt below into your LLM or coding agent (Claude Code, Claude Desktop, Cursor, Codex, Antigravity, etc.) to have it configure the HexaFlow MCP server for your OS and learn how to author rules.

---

```text
Install and configure the HexaFlow MCP server (`hexaflow`) for this machine, then follow the usage workflow below whenever I ask you to create or edit file automation rules.

## 1. Install the MCP server (cross-platform)

1. Detect my OS and locate the installed HexaFlow plugin binary:
   - macOS:   ~/Library/Application Support/HexaAgent/plugins/hexaflow/hexa-flow
   - Windows: %LOCALAPPDATA%\HexaAgent\plugins\hexaflow\hexa-flow.exe
   - Linux:   ${XDG_CONFIG_HOME:-$HOME/.config}/HexaAgent/plugins/hexaflow/hexa-flow
   (If the binary is not at the default path, ask me where HexaAgent/HexaFlow is installed.)

2. Register an MCP stdio server named `hexaflow` using that absolute binary path and args `["--mcp"]`:
   - JSON MCP clients (Claude Desktop, Cursor, Antigravity, etc.):
     {
       "mcpServers": {
         "hexaflow": {
           "command": "<ABSOLUTE_PATH_TO_HEXA_FLOW_BINARY>",
           "args": ["--mcp"]
         }
       }
     }
   - Claude Code CLI:
     claude mcp add hexaflow -- "<ABSOLUTE_PATH_TO_HEXA_FLOW_BINARY>" --mcp
   - Codex CLI (~/.codex/config.toml):
     [mcp_servers.hexaflow]
     command = "<ABSOLUTE_PATH_TO_HEXA_FLOW_BINARY>"
     args = ["--mcp"]

3. Confirm `hexaflow` MCP connects and responds to `get_schema`. If it returns "HexaFlow MCP is disabled in HexaFlow Settings", tell me to enable "Enable MCP server (LLM rule authoring)" in HexaFlow → Settings.

## 2. How to use HexaFlow MCP to create rules

Available tools: `get_schema`, `get_config`, `upsert_folder`, `delete_folder`, `upsert_rule`, `delete_rule`, `dry_run`.

Follow this workflow when I describe a rule in plain text:
1. Call `get_schema` and `get_config` first to see exact condition/action fields, template tokens (`{downloads}`, `{documents}`, `{ym}`, `{name}`, `{stem}`, `{ext}`, `{media_path}`, `{1}`..`{9}`), current OS, and existing watched folders/rules.
2. Use portable path templates (`{downloads}`, `{desktop}`, `{documents}`, etc.) and never use macOS-only actions (`install_mac_dmg`) on Windows or Linux.
3. If the target folder is not watched yet, create it with `upsert_folder`.
4. Test the candidate rule with `dry_run` (using `sample_paths` and/or real watched folders) before saving, and verify expected matches and destinations.
5. Save with `upsert_rule`. Prefer `move_to_trash` over `delete`. If a rule uses `delete` or `run_script`, it is saved disabled by default — show me the dry-run result and ask for my explicit confirmation before calling `upsert_rule` with `confirm_unsafe: true`.
6. Changes hot-reload automatically in the running HexaFlow plugin. Summarize the saved rule and dry-run matches concisely.
```
