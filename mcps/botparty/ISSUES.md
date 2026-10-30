# Open verification issue

## OpenCode 2 client verification is incomplete

`cargo xtask verify botparty` reports all OpenCode checks as "not listed" with OpenCode 2.2.0.
Claude passes on all three doors under both protocols.
The verifier restores the default build before it reports failure.

`xtask/src/main.rs`, `read_opencode`, expects the server name in the third whitespace-separated field.
OpenCode 2 prints the status symbol first and the server name second.
The verifier therefore cannot classify the observed output.

The default OpenCode command also reports background-service state.
After protocol switching, it still reported the modern protocol refusal for Botparty.
A direct initialization request to the running daemon returned `2025-11-25`.
The built, installed, and running executables had identical hashes.

Fresh `mcp list --standalone` checks with temporary configuration reported "No MCP servers configured".
The same result followed successful project registrations through `opencode mcp add` in a temporary directory.
The configuration-loading cause remains unknown. These results do not establish native OpenCode connectivity.

To resolve this issue, establish isolated OpenCode 2 configuration and use a fresh client for each protocol.
Update the output parser and test both connection success and protocol refusal.
Keep these checks free of model calls and restore the default build afterwards.
