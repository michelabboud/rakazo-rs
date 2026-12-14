# Bot tools, runs and computers

60 packages: 0 × A, 36 × B, 24 × C. Run them with `00-common.md` and the package file. Paths of TS files are relative to `/home/michel/projects/rakazo` unless a package names another root. There is no TOOL-6 (its content is in ACC-5, ACC-23 and TOOL-36).

**TOOL-1 comes first.** Every bot tool of every area is registered through it. An area adds one file under `bins/worker/src/run_tools/` and one line in `mod.rs`; it never edits the gate, the loop or the executor. The shortest way to a bot that can act: 1, 36, 2, 3, 10, 8, 9, 39, 11, 13, 5, 4, 12.

## Before the first package (coordinator)

1. Crate dependencies: `crates/core` gets `serde_json` and `url` (TOOL-36); `crates/auth` gets the edge to `aws-lc-rs` (TOOL-37).
2. Empty crate `crates/computers`, with its line in the workspace (TOOL-20).
3. A WebSocket client with rustls (`tokio-tungstenite` is not in `Cargo.lock`): needed by TOOL-55 and 57. The account area asks for the same decision; take it once.
4. `rakazo_db::leases` from MTG-1 before TOOL-14, 24 and 31.
5. Providers whose TypeScript uses a vendor package: the exact published version is downloaded into an empty folder outside both repositories, only to read the requests. Needed for TOOL-50, 51, 52, 54, 55 (Railway), 56 (Exe), 58 and 61. Boxd may speak gRPC: that is a decision before TOOL-54.

## Packages in order

The order inside a part is a valid order. Packages whose needs are met can run side by side when their file lists do not meet; 

**One file many packages touch: `bins/worker/src/dispatch.rs`.** It is in the file lists of TOOL-1, 8, 9, 10, 39, 43 (TOOL-13 changes how it is called), BIL-13, MEM-8, 10, 12, MSG-7, 22, MOD-3, 10, 12 and ORG-14. Never run two of these at once, and run TOOL-1, 10, 8, 9, 39 before the others where their needs allow it: they move most of the file into modules of their own.

### 1 · A bot can act and ask

| Package | Subject | Grade | New lines | Needs |
|---|---|---|---|---|
| [TOOL-1](TOOL-1-run-tool-framework.md) | The framework: registry, run context, limits, errors, effects, audit | C | 1,450 | T5, T6 |
| [TOOL-36](TOOL-36-approval-policy.md) | Approval policy (pure) | B | 900 | T6 |
| [TOOL-2](TOOL-2-run-history.md) | Run history: messages and events of a run | B | 900 | 1, T5, T6 |
| [TOOL-3](TOOL-3-model-loop.md) | Model loop with tools | B | 1,200 (+350 moved) | 1 |
| [TOOL-10](TOOL-10-saved-turn.md) | Saved turn, steering | B | 1,100 | 2, 3, T5 |
| [TOOL-8](TOOL-8-ending-a-run.md) | Ending a run | B | 1,000 | 2, 10, T5 |
| [TOOL-37](TOOL-37-questions-inside-a-call.md) | Questions inside a call | C | 750 | 1, 2, 8, T3 |
| [TOOL-9](TOOL-9-reply-and-progress.md) | Reply and progress, `message_user` | B | 1,300 | 2, 3, 8, 10 |
| [TOOL-39](TOOL-39-start-of-a-run.md) | Start of a run | C | 1,200 | 1, 2, 8, 10 |
| [TOOL-11](TOOL-11-questions-to-the-person.md) | Questions to the person, `ask_user` | C | 1,250 | 1, 2, 10, T3, T5 |
| [TOOL-13](TOOL-13-worker-runs-jobs-side-by-side.md) | The worker runs jobs side by side, stop and drain | B | 1,000 | T5; not beside ORG-14 |
| [TOOL-5](TOOL-5-approval-gate.md) | Approval gate | C | 1,500 | 1, 2, 10, 11, 36, ACC-5 |
| [TOOL-4](TOOL-4-find-tool.md) | `find_tool`, `use_tool`, which tools a run gets | B | 1,150 | 1, 3, CON-17 |
| [TOOL-12](TOOL-12-instructions-of-a-run.md) | Instructions of a run | B | 1,050 | 1, 9, 39; before MEM-9, MEM-13 |
| [TOOL-38](TOOL-38-history-with-tools.md) | History with tools | B | 950 | 2, 3, 10, PAG-5, PAG-19 |
| [TOOL-14](TOOL-14-sweeps-and-stuck-work.md) | Leadership, sweeps, stuck work | B | 1,150 | 8, 13, T5, MTG-1 |
| [TOOL-7](TOOL-7-automatic-review.md) | Automatic review | C | 1,450 | 3, 5, ACC-5, MOD-19, BIL-3 |

### 2 · Computers on the server's own Docker, files, shell, screens

| Package | Subject | Grade | New lines | Needs |
|---|---|---|---|---|
| [TOOL-20](TOOL-20-what-a-computer-provider-promises.md) | What a computer provider promises | B | 1,100 | T2 |
| [TOOL-40](TOOL-40-homes-on-the-servers-disk.md) | Homes on the server's disk | B | 1,200 | 20 |
| [TOOL-15](TOOL-15-starting-a-computer.md) | Starting a computer | B | 1,400 | 20, 40, T2, BIL-14, ORG-1 |
| [TOOL-27](TOOL-27-stopping-and-replacing-a-computer.md) | Stop, boot, reset, replace | B | 1,200 | 15, 40, T2 |
| [TOOL-47](TOOL-47-object-storage-s3.md) | Object storage S3 | C | 1,300 | PAG-4 |
| [TOOL-43](TOOL-43-the-computer-of-a-run.md) | The computer of a run | B | 1,450 | 1, 3, 8, 15, 27, 39, 47 (trait), PAG-4 |
| [TOOL-16](TOOL-16-file-tools.md) | File tools | B | 1,200 | 1, 2, 40, 43, PAG-4, PAG-19 |
| [TOOL-17](TOOL-17-shell-tool.md) | Shell tool, work in the background, output stream & desktop guard | C | 1,350 | 5, 16, 43 |
| [TOOL-32](TOOL-32-taking-and-giving-back-the-screen.md) | Taking and giving back the screen | C | 1,400 | 11, 13, 20, T2, MEM-12 |
| [TOOL-18](TOOL-18-screen-tools.md) | Screen tools | C | 1,400 | 11, 16, 32, 43, BIL-18 |
| [TOOL-19](TOOL-19-page-browser-tools.md) | Page browser tools | C | 1,500 | 16, 18, ACC-15 (fill traits filled by ORG-24, BIL-17, BIL-18) |
| [TOOL-29](TOOL-29-idle-computers-go-to-sleep.md) | Idle computers sleep | B | 1,400 | 13, 14, 15, 17, 20, 27, 32, BIL-14 |
| [TOOL-30](TOOL-30-updating-and-recovering-a-computer.md) | Update and recover a computer | B | 1,000 | 13, 14, 27, 29, 32 |
| [TOOL-34](TOOL-34-changing-the-computer-of-a-bot.md) | Change the computer of a bot | B | 450 | 27, 29, 32, BIL-5 |
| [TOOL-48](TOOL-48-object-storage-azure.md) | Object storage Azure | C | 950 | 47 |
| [TOOL-41](TOOL-41-homes-in-object-storage.md) | Homes in object storage | C | 1,450 | 40, 47 |
| [TOOL-60](TOOL-60-server-update-and-local-host-choice.md) | Server update, local host choice | B | 300 | ORG-1 |

### 3 · Several bots, helpers, cloud agents

| Package | Subject | Grade | New lines | Needs |
|---|---|---|---|---|
| [TOOL-35](TOOL-35-reactions-follow-ups-skipped-pictures.md) | Reactions, follow-ups, skipped pictures | B | 750 | 11, 32, ORG-12 to 14 |
| [TOOL-21](TOOL-21-a-bot-manages-itself-and-others.md) | A bot manages itself and others | C | 1,450 | 1, 5, 39, MOD-12, ORG-22, T4 |
| [TOOL-28](TOOL-28-a-bot-manages-groups-and-children.md) | A bot manages groups and children | C | 1,450 | 5, 21, 34, MEM-23 |
| [TOOL-23](TOOL-23-background-helpers.md) | Background helpers | B | 1,050 | 1, 3, 5, 8, 11, 13, 14, 39, ORG-15 |
| [TOOL-22](TOOL-22-answers-between-bots.md) | Answers between bots | B | 800 | 8, 9, 11, 14, MSG-27 |
| [TOOL-25](TOOL-25-watched-items-feedback-new-space.md) | Watched items, feedback, new space | B | 850 | 1, 8, 10, 14, 39, MEM-18, ORG-4 |
| [TOOL-24](TOOL-24-cloud-agents.md) | Cloud agents | C | 1,400 | 1, 5, 8, 13, 14, MTG-1 |
| [TOOL-26](TOOL-26-cloud-agents-on-a-persons-machine.md) | Cloud agents on a person's machine | C | 1,000 | 24, CON-1 to 8 |
| [TOOL-61](TOOL-61-credential-proxy-of-the-shell.md) | Credential proxy of the shell | C | 800 | 5, 9, 12, 13, 17, ORG-16, 24, 27 |

### 4 · Other places for computers and homes (only the kinds a deployment uses)

| Package | Subject | Grade | New lines | Needs |
|---|---|---|---|---|
| [TOOL-44](TOOL-44-running-commands-and-files-over-exec.md) | Commands and files over exec | B | 1,300 | 20 |
| [TOOL-45](TOOL-45-the-linux-desktop-of-a-computer.md) | The Linux desktop of a computer | C | 1,450 | 18, 19, 32, 44 |
| [TOOL-46](TOOL-46-which-provider-a-call-goes-to.md) | Which provider a call goes to | C | 1,200 | 20, 44, MOD-3, ORG-1 |
| [TOOL-33](TOOL-33-where-computers-run.md) | Where computers run (settings) | C | 1,250 | 20, 46, MOD-3, MOD-18, ORG-1 |
| [TOOL-49](TOOL-49-the-base-for-hosted-desktop-machines.md) | Base for hosted desktop machines | B | 1,150 | 44, 45 |
| [TOOL-55](TOOL-55-railway-and-kubernetes.md) | Kubernetes (run A), Railway (run B) | B | 2,000, two runs | 40, 45, 46 |
| [TOOL-59](TOOL-59-commands-on-the-persons-own-machine.md) | Commands on the person's own machine | C | 1,450 | 44, 46 |
| [TOOL-50](TOOL-50-e2b-and-novita.md) | E2B and Novita | B | 1,100 | 46, 49 |
| [TOOL-51](TOOL-51-daytona.md) | Daytona | B | 1,150 | 45, 46 |
| [TOOL-52](TOOL-52-boat.md) | Boat | B | 2,700, three runs | 33, 45, 46 |
| [TOOL-53](TOOL-53-createos.md) | CreateOS | B | 2,000, two runs | 18, 44, 46 |
| [TOOL-54](TOOL-54-boxd-and-instabox.md) | Boxd and Instabox | B | 1,350 | 45, 46, 49 |
| [TOOL-56](TOOL-56-digitalocean-and-exe.md) | DigitalOcean and Exe | B | 1,250 | 45, 46, 49 |
| [TOOL-57](TOOL-57-incus-and-local-vm.md) | Incus and local VM | B, deep review of the certificate check | 1,250 | 45, 46 |
| [TOOL-58](TOOL-58-wuying.md) | Wuying | B | 1,450 | 18, 33, 46 |
| [TOOL-42](TOOL-42-homes-on-a-remote-disk.md) | Homes on a remote disk | C | 1,500, two runs | 40, 44, one of 50 to 54 |
| [TOOL-31](TOOL-31-earlier-versions-and-retention-of-homes.md) | Earlier versions and retention of homes | C | 900 | 13, 14, 20, 41, 42, MTG-1, BIL-8, BIL-9, ACC-21 |

Notes on the order:

- TOOL-37 stands behind TOOL-8 although it is small: it uses the push sender. Nothing but CON-7 waits for it.
- TOOL-43 needs only the trait of TOOL-47 (artifact store). With files on the server's disk it can run first.
- TOOL-18 and 19 have a trait for payments; without BIL-18 a step that pays is refused. TOOL-19 has one for vault items; without ORG-24 a step that fills one is refused. The line "ORG-16 → TOOL-19" in the organizations plan means "is used by", so there is no circle.
- TOOL-31 works without TOOL-42 when no home lies on a remote disk.
- Part 4: ask which kinds the running deployment uses, and build those. The others answer "not available" through TOOL-46 until they are built.

## Procedures

| Procedure | Package |
|---|---|
| `computer/status`, `files`, `readFile`, `downloadFile` | done in T2 |
| `computer/boot`, `stop`, `reset` | T2 answers them; TOOL-27 moves them onto the shared library |
| `computer/commands`, `dismissDiskWarning`, `heartbeat` | TOOL-29 |
| `computer/update`, `updates`, `recover`, `releaseInterrupted`, `dismissUpdate` | TOOL-30 |
| `computer/homeVersions`, `restoreHomeVersion` | TOOL-31 |
| `computer/takeover`, `release`, `input`, `screenUrl`, `terminalUrl`, `preview`, `uploadFile` | TOOL-32 |
| `computerProvider/get`, `update`, `account/get`, `account/update`, `account/signIn/begin`, `account/signIn/complete` | TOOL-33 |
| `bots/setComputer` | TOOL-34 |
| `updater/status`, `check`, `apply` | TOOL-60 |
| `threads/answer` | TOOL-11 |
| `threads/answerToolQuestion` | TOOL-37 |
| `threads/react`, `skipImage`, `followUp` | TOOL-35 |
| `cloudComputers/size/get`, `set` | handed over: BIL-10 |

## Routes

| Route | Package |
|---|---|
| Screen target (`apps/api/src/computers/screen-proxy.ts`) | TOOL-32 |
| Local computer host, `/api/desktop-settings/rpc/*` (`apps/api/src/computers/local-settings.ts`) | TOOL-60 |
| Desktop forwarding and disconnect | handed over: ACC-13 to 16 |

## Jobs and sweeps

| Job | Package |
|---|---|
| `run.continue` | works (T5); saved turn TOOL-10; side by side TOOL-13 |
| `approval.expire` | TOOL-5 |
| `computer.sleep` | TOOL-29 |
| `computer.update` | TOOL-30 |
| `computer.control-expire` | TOOL-32 |
| `computer.machine-cleanup` | TOOL-31 |
| `cloud_agent.poll` | TOOL-24 |
| `computer.member-cleanup` | handed over: ORG-22 |

| Sweep | Package |
|---|---|
| Frame: one leader, intervals, stop; stuck runs and lost wake-ups | TOOL-14 |
| Outcomes of helpers · answers between bots · watched items | TOOL-23 · TOOL-22 · TOOL-25 |
| Cloud agents | TOOL-24 |
| Idle computers and their runs · updates · stored homes and retention | TOOL-29 · TOOL-30 · TOOL-31 |

## Every built-in bot tool and its owner

The names are those of `rakazo_contracts::bots_builtin` (118), compared with the packages by a script; `find_tool`, `use_tool` and `read_tool_result` come on top.

| Tool | Package here |
|---|---|
| `ask_user` | TOOL-11 |
| `message_user` | TOOL-9 |
| `list_files`, `read_file`, `write_file`, `attach_file` | TOOL-16 |
| `shell` | TOOL-17 |
| `computer_observe`, `computer_act`, `open_path`, `launch_app`, `enter_computer_mode`, `leave_computer_mode`, `request_takeover` | TOOL-18 |
| `browser_navigate`, `browser_snapshot`, `browser_act` | TOOL-19 |
| `spawn_bot`, `update_bot`, `list_fleet`, `archive_bot` | TOOL-21 |
| `create_group`, `update_group`, `organize_bot`, `set_child_instructions`, `set_child_bot_model`, `create_child_routine` | TOOL-28 |
| `run_subagent` | TOOL-23 |
| `cloud_agent_launch`, `cloud_agent_status`, `cloud_agent_reply`, `cloud_agent_cancel` | TOOL-24, TOOL-26 |
| `routine_items`, `feedback`, `create_space` | TOOL-25 |
| `connect_credential_proxy` | TOOL-61 |
| `find_tool`, `use_tool` | TOOL-4 |
| `read_tool_result` | TOOL-3 |

| Tool | Package of another area |
|---|---|
| `user_computer_list`, `user_computer_shell`, `user_computer_observe`, `user_computer_act` | ACC-24 |
| `phone_app_usage` | ACC-16 |
| `update_preferences`, `suggest_approval_rule` | ACC-23 |
| `connect_app`, `add_mcp_server`, `remove_mcp_server` | CON-23 |
| `request_secret` | ORG-19 |
| `generate_secret`, `list_secrets`, `secret_request`, `forget_secret` | ORG-27 |
| `request_purchase`, `purchase_status` | BIL-17 |
| `paid_request` | BIL-18 |
| `service_call` | BIL-19 |
| `read_usage` | BIL-4 |
| `web_search`, `web_fetch` | PAG-13 |
| `save_page` | PAG-14 |
| `generate_image`, `generate_video` | PAG-16 |
| `render_plot` | PAG-18 |
| `show_products` | PAG-20 |
| `skill_read`, `skill_create`, `skill_update`, `skill_delete` | MEM-13 |
| `remember`, `save_memory`, `recall_memory`, `forget_memory`, `reflect_memory`, `read_memory_archive`, `delete_shared_memory`, `suggest_team_learning` | MEM-14 |
| `search_history`, `read_history` | MEM-15 |
| `collections`, `save_collection` | MEM-16 |
| `scratchpad_add`, `scratchpad_complete`, `scratchpad_list`, `scratchpad_remove`, `scratchpad_update`, `board_tickets`, `ticket_get`, `ticket_create`, `ticket_update`, `ticket_comment` | MEM-17 |
| `schedule_create` | MEM-23 |
| `task_catalog`, `schedule_list`, `schedule_events`, `schedule_cancel` | MEM-25 |
| `schedule_update` | MEM-33 |
| `read_meeting_transcript` | MTG-6 |
| `list_calendars`, `list_calendar_events`, `create_calendar_event`, `list_reminders`, `create_reminder`, `complete_reminder` | MTG-10 |
| `call_user`, `end_call` | MTG-14 |
| `place_call`, `read_phone_call` | MTG-16 |
| `workspace_calendar` | MTG-19 |
| `broadcast_team_chat_reply`, `get_team_chat_message_link`, `delete_team_chat_message` | MSG-17 |
| `read_email`, `delete_email`, `claim_email_address`, `send_email` | MSG-19 |
| `message_bot`, `handoff_to_bot`, `post_to_group` | MSG-27 |
| `connect_agent`, `respond_agent_connection`, `message_agent` | MSG-28 |

Tools known only during a run (MCP servers, connected apps, added sources) come through `RunToolSource` of TOOL-1: CON-7, CON-15, CON-17, CON-18, CON-21. MSG-19's `send_email` and the approval texts of other tools use TOOL-5 and TOOL-36 as they are.

## Already works

Docker computers in `bins/supervisor`; the providers `docker`, `fake`, `none`; `bins/updater` and its client; the T2 procedures above; settlement of runs (T5); trusted link sites (T6).

## Handed over

| What | To |
|---|---|
| Approval rules and automatic review settings (`approvalRules/*`, `autoReview/*`) | ACC-5 |
| `threads/stop`, `stopHelper`, `retry` · messages to a busy bot · waiting for a busy chat | ORG-15 · ORG-12, 13 · ORG-14 |
| Other `threads/*` (clear, snooze, `sendWithRoutines`) · `runs/list` | ORG-30 · MEM-30 |
| Back-off and retry of routines (called by TOOL-8 and 39) | MEM-32 |
| Clean-up of calls that wait for a device · vault values of a run | ACC-16 · ORG-19, ORG-24 |
| Limit of started computers · sizes · the mail about deleted homes | BIL-14 · BIL-10 · ACC-21 |
| Deleting a computer as an operator · `home-storage` and `shared-storage` CLIs | OPS-8 · OPS-14 |
| Hourly retention of saved homes (`home-retention.ts:101`) | TOOL-31 |

## Without a home

- The screen programs inside the desktop app and the build of the E2B template stay in TypeScript. They are not part of the server.

## Notes for other areas

- TOOL-22 does not send messages between bots. The one function that does is in MSG-27.
- ORG-1 needs TOOL-1's `audit_events.rs`. TOOL-1 therefore runs before ORG-1 and the accounts packages.
- Packages 44 to 46 and 49 to 59 cite long blocks of provider code. Those longer than about 60 lines were read for structure and comments; where a package and the cited block differ in a detail, the block is right.
- Dependencies on T2, T3, T5 and T6 mean "merged in main".
