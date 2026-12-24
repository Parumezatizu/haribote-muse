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
- `hermes mcp list` — `t3-code` should show `http://127.0.0.1:3773/mcp` as enabled (config in `~/.hermes/config.yaml` under MCP, `Authorization: Bearer ${T3_CODE_MCP_TOKEN}`).
- Live probe: `t3_project_list` and `t3_thread_list(limit: 5, allProjects: true)`. Threads launched by an agent show `creationSource: "mcp"`; user threads show `"web"`.
- `t3-environment-links` lists the user's other linked machines.

## Session reuse & cleanup (user preference)
- Reuse is situational, not mandated: when the task is clearly related to an existing thread's context/work, reuse that thread with `t3_thread_send` (a completed thread keeps its context and starts a new turn); for unrelated tasks or when a fresh/isolated context is better, launch a new thread as usual.
- When a task on a thread is finished, mark that thread resolved with `t3_thread_organize(action: "settle", threadId: ...)` (対応済み). Do not settle unrelated user-driven threads or threads still running. A failed turn/queued message leaves a thread active.

## Procedure
1. **Pick the project** — `t3_project_list` returns `id` + `workspaceRoot`. Use `scratch: true` for no-project scratch work (never together with `projectId`).
2. **Launch a thread** — `t3_thread_launch(title, message, projectId, runtimeMode, interactionMode, workspaceStrategy, modelSelection, notifyOnCompletion, clientRequestId)`.
   - Write `message` as a self-contained brief: goal, context, constraints, acceptance/verification. The thread does not see the Hermes/Discord conversation.
   - `workspaceStrategy`: `root` edits the user's checked-out project; `worktree` (with `baseRef`, e.g. `origin/main`, `startFromOrigin: true`) gives independent work; `existing_worktree` binds an existing worktree.
   - Pass `modelSelection` (`{instanceId, model}`) whenever the target project/scratch has no default model — otherwise launch fails with `invalid_request`. Get valid pairs from `orchestrator_capabilities`; the `pi` instance with `opencode-go/deepseek-v4.1-flash` is a cheap working choice.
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
- Install the `muse-ops` Rust binary to `~/.local/bin/muse-ops` (or set `MUSE_OPS_BIN`) and copy `scripts/muse-ops-thread-watch.sh` to `~/.hermes/scripts/<name>.sh`. Pass `THREAD_ID` (and later `JOB_ID`) through the cron environment.
- Register a silent no-agent cron: `hermes cron create "every 5m" --name "<name>" --no-agent --script <file>.sh --deliver discord:<chat_id> --no-wrap-response --catch-up off --repeat 288` (script paths must be relative to `~/.hermes/scripts/`; Hermes cron treats `.sh`/`.bash` as shell scripts).
- The watcher (`muse-ops thread-watch`) prints nothing while running/waiting, and on the first terminal state writes a marker under `~/.hermes/cache/` (prevents duplicates), prints title + link + last assistant message, then runs `hermes cron pause <job_id>`. Empty stdout in a no_agent cron run is silent.
- Verify with one manual run: exit 0 and zero bytes of output while the thread is still running.
- **Server health monitoring is separate from per-thread watchers.** Use `scripts/muse-ops-service-watch.sh` (which execs `muse-ops service-watch`) via a no-agent cron (`every 5m`, `--catch-up off`) to check `systemctl --user is-active t3code.service` and `http://127.0.0.1:3773/`; persist last health under `~/.hermes/cache/`, emit only on healthy↔down transitions, and verify a healthy tick exits 0 with empty stdout.

## Common rules on the host
Before choosing models, Windows targets, or writing shared memory, read the authoritative T3 Code/DSH common rules at `~/.dsh/AGENTS.md`: model routing (§ Pi 経由の Gemini Task 委任), Windows常用PC SSH rules (§ Windows常用PCへのSSH作業), and the shared-memory ownership boundary (§ 役割分界). Follow that file; this skill only summarizes what changes for Hermes-side launches.

## Model routing
- When the user assigns a Carbon main thread (or asks for orchestration-only), tell it to concentrate on orchestration and explicitly pick DeepSeek (`opencode-go/deepseek-v4.1-flash`, default/low reasoning) for workers; the Carbon thread still owns final artifact verification.
- Change an existing thread's provider/model/options with `t3_thread_configure(threadId, modelSelection)` (permission modes stay); launch-time `modelSelection` only applies to new threads.
- On the `pi` instance, the `gemini-web-local/gemini-*-task` models (e.g. `gemini-neon-task`, `gemini-carbon-task`, `gemini-helium-task`) draw from a quota pool SEPARATE from the `antigravity` provider's Gemini quota. The authoritative routing rules live in `~/.dsh/AGENTS.md` (§ Pi 経由の Gemini Task 委任): default worker Helium (`gemini-helium-task`, always pass `thinking`), Carbon/Neon only when named; DeepSeek is the fallback only if Helium is unavailable (never switch unasked). User notes: Neon is good value with strong orchestration; Carbon drains fast; Helium and Neon share a quota pool, so burning Helium can starve Neon — the user therefore often explicitly names DeepSeek as the worker; honour the explicit model choice.

## Pitfalls
- **Treat T3 completion claims as self-reports; verify the claimed artifacts before reporting success.** A completed thread can describe code changes, test counts, file paths, builds, commits, or pushes that do not exist — including a verbose final report after doing only environment checks. Before reporting success, check the claimed paths exist and that their mtimes fall after the run started; run the test command and count actual `test result` lines; check `git status`, `git log`, and the remote (`gh api repos/<owner>/<repo>/commits/<sha>` or `git ls-remote`); for Windows builds verify the exact `dist` path over SSH. Ask T3 to confirm in-thread by echoing actual `pwd`/hostname/paths/test output when claims mismatch. Model brand or reputation is not a reliability guarantee: a strong orchestration model can still emit a confident completion report after only environment checks; verify the artifacts regardless and get the thread's factual correction before re-implementing. Relatedly, a parent thread can show `failed` while a subagent completed and left real result files in the scratch worktree — check child threads and the worktree (`worktreePath` from `t3_thread_list`) before telling the user there are no results, but do not assume a non-empty work is there: `worktreePath` may be an empty directory while the shell actually ran in another cwd.
- A send to a finished child thread starts a NEW task and returns a `taskId`; it is not a continuation of the prior run.
- `notifyOnCompletion` is best effort — never rely on it as the only completion path for multi-step work; poll with `t3_thread_wait` when the result is needed now.
- Reuse `clientRequestId` on retry to avoid duplicate threads; a miss from `t3_thread_list(clientRequestId=...)` may still be in flight.
- `t3_thread_wait` is capped at 45s per call — loop short waits rather than one long one.
- **Caller capability caps what an MCP launch can do.** A caller at `approval-required` gets `capability_denied` from `t3_project_create` and `runtime_mode_escalation_denied` when passing `runtimeMode: "full-access"`. Omit `runtimeMode` to inherit the caller's mode. To work on a repo that is not a registered project, launch `scratch: true` and put the absolute repo path in the brief — the thread's scratch worktree lives under `~/.t3/scratch/<slug>` but its shell can edit the given path; tell it in the brief not to stash/clean/touch unrelated local modifications.
- **A thread waiting on an approval looks `running`.** `t3_thread_read` shows `pendingRequestCount > 0` / `waitingForInput: true` while `t3_pending_request(action:"list")` returns no `requestIds` (permission approvals are not listed there). Stop polling and tell the user to approve in the T3 Code UI.
- **Discover choices with `orchestrator_capabilities`**: provider instances, model ids/options, allowed `runtimeModes` per provider, and constraints (disabled / CLI missing). Use it instead of guessing model or runtime-mode names.
- **Consecutive rejected calls trigger a ~60s pause on the MCP server.** Fix the offending arguments (permission/model/quote issues) before retrying; don't re-send the rejected payload.
- Never make repo edits directly from Hermes when T3 Code is the designated dev surface.
- A static `T3_CODE_MCP_TOKEN` minted via `t3 auth session issue --subject mcp-client` has no runtime-mode ceiling, so Hermes is treated as `approval-required` and `t3_thread_launch(runtimeMode: "full-access")` fails with `runtime_mode_escalation_denied`. To make launches run unattended at full access, mint a full-access OAuth MCP token on the T3 host: `t3 auth pairing create --json` → POST `/oauth/mcp/register` (client_name, redirect_uris) → POST `/oauth/mcp/decision` with `{authorization:{client_id,redirect_uri,code_challenge(S256),code_challenge_method:"S256",state,resource:"<origin>/mcp",response_type:"code"}, decision:{_tag:"pairing-code", code:<pairing credential>, access:"full-access"}}` → POST `/oauth/mcp/token` as `application/x-www-form-urlencoded` (grant_type, code, redirect_uri, client_id, code_verifier, resource). Put the access_token in `~/.hermes/.env` as `T3_CODE_MCP_TOKEN` and run `/reload mcp` in the chat to reconnect. OAuth tokens expire (observed 30 days) — re-mint before expiry.
- For a DeepSeek main agent in T3 Code, do not raise thinking/reasoning effort (avoid high/max): DeepSeek tends to over-deliberate; keep the default or low.
- **`status: waiting` with pending background tasks is NOT finished.** A top-level thread can sit at `waiting` with `activeRunId` null while delegated subagents keep running (`t3_thread_list` shows `pendingBackgroundTasks`). Treat it as active work: do not report completion, do not restart the T3 service, and have any deferred hook require no `pendingBackgroundTasks`. Conversely, `waiting` with `waitingForInput: true` / `pendingRequestCount > 0` means it needs the user's approval in the T3 UI (which `t3_pending_request` cannot grant).
- **Blind-eval fixtures need globally unique synthetic message IDs.** When a delegated harness imports many synthesized threads into one history SQLite, duplicate local IDs (e.g. reused `m1`..`m8` across suites) abort ingestion with `UNIQUE constraint failed: messages.message_id` before a single case is scored, wasting the blind run. Require the brief to prefix message IDs with the suite/thread ID and validate uniqueness before freezing/running the holdout.
- **Public-repo docs: sanitize then verify the pushed bytes.** When asked to publish a report to a public GitHub repo, prepare the markdown first, have T3 add it verbatim and push, then verify from the host with `gh api repos/<owner>/<repo>/contents/<path> --jq '.content' | base64 -d | sha256sum` against the local file and confirm the latest commit + blob URL. Public content must contain no usernames/home paths, internal IPs/hostnames, tokens, or real incident data; phrase runtime bindings generically (loopback / Tailscale) instead.
- **Service-affecting T3 operations restart and kill running turns.** Before changing access or restarting the T3 service, check for active work: `t3 status --json` shows `lan.enabled`, `~/.t3/service.env` holds `T3CODE_LAN=true|false`, and `t3 thread list` / `t3 thread show <id> --json` show `status` plus `pendingBackgroundTasks`. To lock T3 to loopback/tailnet-only, run `t3 up --no-lan --yes` (stops running turns); keep remote access through an existing `tailscale serve` route to `127.0.0.1:3773` (check `tailscale serve status`). If threads or subagents are still running, defer the switch with a transient `systemd-run --user --unit=...` script that polls thread status and runs `t3 up --no-lan --yes` only after terminal status with no active run.
- **`--no-lan` breaks Tailscale-IP clients; preserve the origin with a tailnet-only forwarder.** `t3 up --no-lan --yes` leaves T3 bound to `127.0.0.1:3773` only, so desktop/mobile clients pointed at the Tailscale IP stop connecting, and opening the existing `tailscale serve` URL is a different origin (cookies are origin-scoped → lands on `/pair`). To keep LAN closed without re-pairing anyone, add a systemd user TCP forwarder that binds only the tailscale0 IPv4/IPv6 addresses on :3773 and pipes to `127.0.0.1:3773`; then verify loopback and tailscale IP return 200 while the LAN IP is refused. Check `tailscale status` / `ip -brief addr` for the current tailscale addresses before hardcoding them.
- **Loopback-only companion services break browser-side T3 panels; forward those ports too.** The T3 web memory panel computes its API base from the browser hostname plus the daemon's port (e.g. `:18796`), not through T3's own proxy. After binding the daemon to `127.0.0.1`, Hermes/MCP tools keep working while the panel appears "down" on remote desktops. Keep LAN closed but add the companion port to the same tailnet-only TCP forwarder systemd unit, then verify `http://<tailscale-ip>:18796/api/health` returns OK and the LAN IP is refused. A T3 page opened via a different origin (e.g. Tailscale Serve HTTPS host) constructs that host + daemon port, so it still won't hit an IP-bound forwarder — use the direct Tailscale-IP page URL (or serve the companion port on the same hostname if needed).
- **`429: {"message":"Model endpoint returned HTTP 429"}` after retries is provider quota/rate-limit on the thread's main agent model — not a T3/MCP outage or lost subtask output.** Read the thread's model (`t3_thread_read`; `t3 thread show <id> --json`), and inspect the worktree for child results before assuming failure. Carbon burns quota fast and shares a pool with Helium/Neon. Resume with `t3_thread_configure` on a working model (e.g. `pi` + `opencode-go/deepseek-v4.1-flash` or a Gemini Neon/Helium task) then `t3_thread_send`, or settle the thread if its deliverables were already pushed.
