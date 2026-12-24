---
name: t3-code-delegation
description: "Delegate repo work to T3 Code threads via MCP."
version: 1.0.0
author: Hermes Agent
license: MIT
metadata:
  hermes:
    tags: [t3-code, mcp, delegation, threads, orchestration]
    related_skills: [hermes-agent, claude-code, codex]
---

# T3 Code Delegation

Trigger: any repository edit, build, or review that belongs in T3 Code, or checking whether the T3 Code message channel is live.

T3 Code owns repository edits, builds, and reviews; Hermes orchestrates, follows up, and reports back. Route repo work through T3 Code threads instead of editing repo files on the Hermes host.

## When to Use
- Delegating a repo task to T3 Code, polling its progress, steering a running thread, or relaying its result.
- Verifying the `t3-code` MCP channel before starting dev work.

## Channel check (read-only)
- `hermes mcp list` — `t3-code` should show your T3 MCP endpoint (default `http://127.0.0.1:3773/mcp`) as enabled (configured in `$HERMES_HOME/config.yaml` under MCP, e.g. `Authorization: Bearer ${T3_CODE_MCP_TOKEN}`).
- Live probe: `t3_project_list` and `t3_thread_list(limit: 5, allProjects: true)`. Threads launched by an agent show `creationSource: "mcp"`; user threads show `"web"`.
- `t3_environment_links` lists any other linked machines.

## Session reuse & cleanup
- Reuse is situational, not mandated: when the task is clearly related to an existing thread's context/work, reuse that thread with `t3_thread_send` (a completed thread keeps its context and starts a new turn); for unrelated tasks or when a fresh/isolated context is better, launch a new thread as usual.
- When a task on a thread is finished, mark that thread resolved with `t3_thread_organize(action: "settle", threadId: ...)`. Do not settle unrelated user-driven threads or threads still running. A failed turn/queued message leaves a thread active.

## Procedure
1. **Pick the project** — `t3_project_list` returns `id` + `workspaceRoot`. Use `scratch: true` for no-project scratch work (never together with `projectId`).
2. **Launch a thread** — `t3_thread_launch(title, message, projectId, runtimeMode, interactionMode, workspaceStrategy, modelSelection, notifyOnCompletion, clientRequestId)`.
   - Write `message` as a self-contained brief: goal, context, constraints, acceptance/verification. The thread does not see the Hermes/Discord conversation.
   - `workspaceStrategy`: `root` edits the checked-out project; `worktree` (with `baseRef`, e.g. `origin/main`, `startFromOrigin: true`) gives independent work; `existing_worktree` binds an existing worktree.
   - Pass `modelSelection` (`{instanceId, model}`) whenever the target project/scratch has no default model — otherwise launch fails with `invalid_request`. Discover valid pairs with `orchestrator_capabilities` rather than hardcoding model IDs.
   - `notifyOnCompletion: true` asks for one best-effort wake when the first run ends.
3. **Follow up / steer** — `t3_thread_send(threadId, message, mode)`:
   - `auto` starts an idle thread, steers a running turn, or queues
   - `queue` adds the next turn
   - `steer` delivered between tool calls
   - `restart` interrupts and restarts
   - `freshContext: true` starts a new provider session without the thread's earlier context (never steers)
   - `outputSchema` demands structured output, read back as `output` from `t3_thread_wait` (never steers)
   - Pass the raw UUID as `threadId` when the id came from `t3_thread_list` / `t3 thread show`; prepending `mcp:launch:` to a web-thread UUID returns `thread_not_found`. For threads launched through MCP, pass the returned `mcp:launch:...` id verbatim to send/wait and watcher scripts.
4. **Read results** — `t3_thread_wait(threadId, timeoutMs)` (max 45000; idle returns at once). On timeout call again; `t3_thread_read` gives full state (title, status, latest run, items). `t3_thread_list(titleContains=...)` finds a thread.
5. **Report back** — cite the thread's `link` verbatim. Link PRs/issues with `link_pull_request` / `link_issue`; read PR state with `pull_request_read`.
6. **Thread questions** — `t3_pending_request(action: "list")`, then `read` / `respond` with `answers`. Permission approvals are not listed there.

## Reporting when a long-running thread finishes (non-blocking)
Do not burn turns polling `t3_thread_wait` for minutes, and do not rely on `notifyOnCompletion` alone. When the user asks "report when that thread is done":
- Read state without MCP: `t3 thread show <threadId> --json --messages 10` on the T3 host prints `{thread:{status,pendingRequestCount,waitingForInput,title,link},messages:[{role,text}]}`. Treat `completed` / `failed` / `cancelled` / `interrupted` / `rolled_back` as terminal; `pendingRequestCount > 0` or `waitingForInput` still means it is waiting on the user, not done.
- When the `t3-thread-watch` Hermes plugin (`~/.hermes/plugins/t3-thread-watch/`) is enabled, every `t3_thread_launch` and `t3_thread_send` automatically runs `muse-ops thread-watch-ensure --thread-id <id> --rearm` via `post_tool_call` to ensure a 1-minute watcher cron (`every 1m`, `--repeat 1440`), dedupe existing watchers, and re-arm paused watchers on new turns.
- Manual ensure/fallback: `muse-ops thread-watch-ensure --thread-id <id> --title "<title>" --rearm` (or `hermes cron create "every 1m" --name "<name>" --no-agent --script <file>.sh --deliver discord:<chat_id> --no-wrap-response --catch-up off --repeat 1440`; script paths must be relative to `$HERMES_HOME/scripts/`).
- The watcher (`muse-ops thread-watch`) prints nothing while running/waiting, and on the first terminal state writes a marker under `STATE_DIR` (default `$HERMES_HOME/cache`, prevents duplicates), summarizes the final assistant message via DeepSeek (`deepseek-v4.1-flash`, with 1200-char raw fallback on error), prints title + link + summary, then runs `hermes cron pause <job_id>` when `JOB_ID` is set. Empty stdout in a no-agent cron run is silent.
- Verify with one manual run: exit 0 and zero bytes of output while the thread is still running.
- **Server health monitoring is separate from per-thread watchers.** Use `scripts/muse-ops-service-watch.sh` (which execs `muse-ops service-watch`) via a no-agent cron (e.g. `every 5m`, `--catch-up off`) to check `systemctl --user is-active <T3_SERVICE_NAME>` (default `t3code.service`) and `<T3_HEALTH_URL>` (default `http://127.0.0.1:3773/`); persist last health under `STATE_PATH` (default `$STATE_DIR/t3_service_watch_state.json`), emit only on healthy↔down transitions, and verify a healthy tick exits 0 with empty stdout.

## Host policy and model routing
- If the host maintains a shared agent policy file (for example `~/.config/harness-policy/` or a repo/home `AGENTS.md`), read that file before choosing models, remote SSH targets, or shared-memory destinations.
- Change an existing thread's provider/model/options with `t3_thread_configure(threadId, modelSelection)` (permission modes stay); launch-time `modelSelection` only applies to new threads.
- **Discover choices with `orchestrator_capabilities`**: provider instances, model IDs/options, allowed `runtimeModes` per provider, and constraints (disabled / CLI missing). Always honour explicit user model choices and provider quota boundaries (for example, separating orchestration and worker models when providers share a quota pool, and keeping reasoning effort appropriate to the model).

## Pitfalls
- **Treat T3 completion claims as self-reports; verify the claimed artifacts before reporting success.** A completed thread can describe code changes, test counts, file paths, builds, commits, or pushes that do not exist — including a verbose final report after doing only environment checks. Before reporting success, check the claimed paths exist and that their mtimes fall after the run started; run the test command and count actual `test result` lines; check `git status`, `git log`, and the remote (`gh api repos/<owner>/<repo>/commits/<sha>` or `git ls-remote`); for remote builds verify the exact output path on the target host. Ask T3 to confirm in-thread by echoing actual `pwd`/hostname/paths/test output when claims mismatch. Relatedly, a parent thread can show `failed` while a subagent completed and left real result files in the scratch worktree — check child threads and the worktree (`worktreePath` from `t3_thread_list`) before telling the user there are no results, without assuming `worktreePath` is non-empty.
- A send to a finished child thread starts a NEW task and returns a `taskId`; it is not a continuation of the prior run.
- `notifyOnCompletion` is best effort — never rely on it as the only completion path for multi-step work; poll with `t3_thread_wait` when the result is needed now.
- Reuse `clientRequestId` on retry to avoid duplicate threads; a miss from `t3_thread_list(clientRequestId=...)` may still be in flight.
- `t3_thread_wait` is capped at 45s per call — loop short waits rather than one long one.
- **Caller capability caps what an MCP launch can do.** A caller at `approval-required` gets `capability_denied` from `t3_project_create` and `runtime_mode_escalation_denied` when passing `runtimeMode: "full-access"`. Omit `runtimeMode` to inherit the caller's mode. To work on a repo that is not a registered project, launch `scratch: true` and put the absolute repo path in the brief — tell it in the brief not to stash/clean/touch unrelated local modifications.
- **A thread waiting on an approval looks `running`.** `t3_thread_read` shows `pendingRequestCount > 0` / `waitingForInput: true` while `t3_pending_request(action:"list")` returns no `requestIds` (permission approvals are not listed there). Stop polling and tell the user to approve in the T3 Code UI.
- **Consecutive rejected calls trigger a ~60s pause on the MCP server.** Fix the offending arguments (permission/model/quote issues) before retrying; don't re-send the rejected payload.
- Never make repo edits directly from Hermes when T3 Code is the designated dev surface.
- A static `T3_CODE_MCP_TOKEN` minted via `t3 auth session issue --subject mcp-client` has no runtime-mode ceiling, so Hermes is treated as `approval-required` and `t3_thread_launch(runtimeMode: "full-access")` fails with `runtime_mode_escalation_denied`. To make launches run unattended at full access, mint a full-access OAuth MCP token on the T3 host: `t3 auth pairing create --json` → POST `/oauth/mcp/register` (client_name, redirect_uris) → POST `/oauth/mcp/decision` with `{authorization:{client_id,redirect_uri,code_challenge(S256),code_challenge_method:"S256",state,resource:"<origin>/mcp",response_type:"code"}, decision:{_tag:"pairing-code", code:<pairing credential>, access:"full-access"}}` → POST `/oauth/mcp/token` as `application/x-www-form-urlencoded` (grant_type, code, redirect_uri, client_id, code_verifier, resource). Put the access_token in `$HERMES_HOME/.env` as `T3_CODE_MCP_TOKEN` and run `/reload mcp` in the chat to reconnect. OAuth tokens expire — re-mint before expiry.
- **`status: waiting` with pending background tasks is NOT finished.** A top-level thread can sit at `waiting` with `activeRunId` null while delegated subagents keep running (`t3_thread_list` shows `pendingBackgroundTasks`). Treat it as active work: do not report completion, do not restart the T3 service, and have any deferred hook require no `pendingBackgroundTasks`. Conversely, `waiting` with `waitingForInput: true` / `pendingRequestCount > 0` means it needs the user's approval in the T3 UI (which `t3_pending_request` cannot grant).
- **Public-repo docs: sanitize then verify the pushed bytes.** When asked to publish a report to a public GitHub repo, prepare the markdown first, have T3 add it verbatim and push, then verify from the host with `gh api repos/<owner>/<repo>/contents/<path> --jq '.content' | base64 -d | sha256sum` against the local file and confirm the latest commit + blob URL. Public content must contain no usernames/home paths, internal IPs/hostnames, tokens, or real incident data; phrase runtime bindings generically (loopback / tailnet) instead.
- **Service-affecting T3 operations restart and kill running turns.** Before changing access or restarting the T3 service, check for active work: `t3 status --json` shows `lan.enabled`, `~/.t3/service.env` holds `T3CODE_LAN=true|false`, and `t3 thread list` / `t3 thread show <id> --json` show `status` plus `pendingBackgroundTasks`. To lock T3 to loopback/tailnet-only, run `t3 up --no-lan --yes` (stops running turns). If threads or subagents are still running, defer the switch with a transient `systemd-run --user --unit=...` script that polls thread status and runs `t3 up --no-lan --yes` only after terminal status with no active run.
- **`--no-lan` breaks tailnet-IP clients; preserve the origin with a tailnet-only forwarder.** `t3 up --no-lan --yes` leaves T3 bound to `127.0.0.1:<port>` only, so desktop/mobile clients pointed at the tailnet IP stop connecting, and opening a different HTTPS origin is a different cookie origin (lands on `/pair`). To keep LAN closed without re-pairing clients, run `muse-ops tailnet-forward` bound only to the tailnet IPv4/IPv6 addresses forwarding to `127.0.0.1`; then verify loopback and tailnet IP return 200 while the LAN IP is refused.
- **Loopback-only companion services break browser-side T3 panels; forward those ports too.** Companion panels (such as a memory daemon) often compute their API base from the browser hostname plus the daemon's port, not through T3's proxy. Add the companion port to `FORWARD_PORTS` in `muse-ops tailnet-forward` and verify the companion health endpoint over the tailnet IP while confirming the LAN IP is refused.
- **`429: {"message":"Model endpoint returned HTTP 429"}` after retries is provider quota/rate-limit on the thread's main agent model — not a T3/MCP outage or lost subtask output.** Read the thread's model (`t3_thread_read`; `t3 thread show <id> --json`), and inspect the worktree for child results before assuming failure. Resume with `t3_thread_configure` on an available model from `orchestrator_capabilities` then `t3_thread_send`, or settle the thread if its deliverables were already pushed.
