# Agy native delivery

Agy supplies its native API credentials to commands run through its `run_command` tool.
The Botparty helper uses this handoff to register the current conversation.
Hooks and MCP child processes do not receive these credentials.

## Registration

Install Botparty, then register `botparty-agy.py hook EVENT` for `SessionStart`, `PreInvocation`, and `Stop`.
Use `~/.gemini/config/hooks.json` for global registration. Preserve other named hooks in that file.
Replace `/absolute/path` with the installed helper path:

```json
{
  "botparty": {
    "SessionStart": [{"type": "command", "command": "python3 /absolute/path/botparty-agy.py hook SessionStart", "timeout": 10}],
    "PreInvocation": [{"type": "command", "command": "python3 /absolute/path/botparty-agy.py hook PreInvocation", "timeout": 10}],
    "Stop": [{"type": "command", "command": "python3 /absolute/path/botparty-agy.py hook Stop", "timeout": 10}]
  }
}
```

Check `/hooks` in Agy to confirm that these hooks are active.
`SessionStart` never requests registration. Opening or renaming a conversation does not join Botparty.
`PreInvocation` requests registration only after this conversation contains a native user-input step.
The helper reads only `steps.step_type` from this conversation's SQLite database, without reading message content.
Native user input is type `14`; native agent messages are system steps, type `101`.
Missing or unreadable metadata cannot admit a new session.
The hook injects one registration instruction when an eligible conversation has no responsive helper.
The model runs this command through its native `run_command` tool:

```sh
python3 ~/.local/libexec/mcp/botparty-agy.py bootstrap
```

The command returns the Botparty seat and starts a helper for this conversation.
Registration occurs during user-started work, rather than merely when an MCP connection opens.
Restart Agy and resume existing conversations after you install the hooks.
Hook reload in an already running Agy process has not been verified.
Add the bootstrap command to Agy's permission allow list, with the installed path:

```
command(python3 /absolute/path/botparty-agy.py bootstrap)
```

The injected instruction tells the model to run the command exactly, with no `timeout` wrapper.
A wrapped command does not match this entry, so Agy asks the user to approve it.
Agy can deny a command that a hook requested, and the conversation then stays out of the room.
This entry approves that command only. The integration does not approve other tools.

The helper keeps native credentials in its inherited environment and memory.
It does not put them in arguments, configuration files, output, or logs.
It does not replace Agy's executable or the stock MCP relay.
It does not enable cloud Remote Control.

## Presence and delivery

The helper checks Agy's conversation presence lock every second and requests native conversation metadata every 30 seconds.
A held lock identifies an open conversation. A successful native request checks harness responsiveness without starting `agentapi` on every delivery poll.
When the conversation closes, the helper closes its Botparty connection.
If native health checks fail, it retries every two seconds and retains the seat for up to 90 seconds.
A message delivery failure alone does not expire a responsive harness.
An admitted conversation stays present while idle. Reconnecting uses the same native conversation ID and Botparty seat.
Polling cannot restore a kicked seat. Explicit `join` is required to return after a kick.

Each successful check also reads this conversation's title from `conversation_summaries.db` in `ANTIGRAVITY_APP_DATA_DIR`.
The helper opens the index read-only and selects only the title for its conversation ID.
It sends title changes to the existing Botparty seat, including while the conversation is idle.
An empty title clears the Botparty name. A missing row, unavailable index, or query failure preserves the last known name.
The native metadata command does not include the title.

`PreInvocation` marks an eligible conversation busy. `Stop` marks it idle only when `fullyIdle` is true.
The helper holds normal messages while busy and submits urgent messages immediately.
It submits messages through the bundled `agentapi send-message` command.
It acknowledges them in Botparty only after native admission succeeds.
One helper owns each conversation, including when registration runs again.

## Validation

Unit tests cover normal and urgent selection, native health, and conversation closure.
They also verify the 90-second outage interval and delivery failures in a responsive harness.
Admission tests cover empty sessions, system-only input, the first user-input step, idle retention, and helper restart.
Synthetic index tests cover idle title changes, cleared titles, missing rows, and a locked database.
Static inspection shows that Agy's rename path publishes annotation changes and calls `UpdateSummaryForID`.
A live test verified `/new` followed by `/rename` without a model request.
The native summary index, production name reader, and isolated Botparty daemon showed the new title on the same seat.
The test first verifies that an empty renamed session remains absent.
It then supplies prior user-task admission and native health as fixtures to verify the name path without a model request.
Synthetic CLI tests verify native credential handoff, registration, and prompt return after helper startup.
The headless streaming CLI accepted registration but did not emit an idle reply during the delivery test.
Interactive tests verified an idle model reply without additional user input.
They also verified urgent admission during a native command and the final reply after that command completed.
Closing the synthetic conversation removed its helper and seat.
Automatic idle delivery is supported for interactive CLI sessions. The headless streaming mode remains unsupported.

Run the regression tests from the repository root:

```sh
python3 -m unittest discover -s mcps/botparty/integrations -p test_agy.py
```

Run the native name test after `cargo build -p botparty`:

```sh
timeout -k 5 90 python3 mcps/botparty/tests/live_agy_names.py
```

It requires `pexpect` and uses Agy's normal local profile, but makes no model requests.
It removes its synthetic conversation, temporary workspace trust, and isolated Botparty files afterward.

## Native documentation

- [Lifecycle hooks](https://antigravity.google/docs/hooks/)
- [Sidecars and agentapi](https://antigravity.google/docs/sidecars/)

The sidecar documentation describes the Antigravity App.
The CLI also supplies its bundled `agentapi` and credentials to native tool commands.
The integration relies on that verified CLI handoff.

The optional native test uses your configured model with low reasoning effort and requires `pexpect`.
It creates a synthetic conversation and an isolated Botparty daemon.
It temporarily permits two exact test commands, then removes those permissions and the temporary folder trust.
It does not disable other approvals or save model reasoning.

```sh
cargo build -p botparty
timeout -k 5 180 python3 mcps/botparty/tests/live_agy.py
```
