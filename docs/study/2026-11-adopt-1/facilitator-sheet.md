# Facilitator Sheet — `ADOPT-1` Round-One Study

Protocol and observation checklist for running round one of the first-use study ([design 0059 D4](../../design/0059-first-users.md#d4-a-study-of-first-use-adopt-1), decision Q37).
**Status:** **Planned** (no session has run yet; record zero findings here).

---

## 1. Pre-study screening (before inviting anyone)

Per [design 0059 D4](../../design/0059-first-users.md#d4-a-study-of-first-use-adopt-1), screen 10 to 20 developers or students before any installation:

1. Ask one question without mentioning OxideSwarm installation:
   > "In the last week, did you wait more than five minutes for your computer to finish something? What was it?"
2. Tally the answers offline as counts per category (`Rust/C++ build or test`, `ML/GPU run`, `video/render batch`, `none / instant`, etc.) with **no names attached**.
3. Invite **3 to 5 people** who answered "yes", named a job, and have two machines (or pair with a second study machine on your LAN/WAN). People you already know are acceptable in round one (round two requires at least two strangers).
4. Apply the screening check before proceeding:

| Screening outcome | Action |
|---|---|
| Most named jobs are slow builds or tests | Proceed with round one as written |
| Most named jobs need a GPU or a language model | Review target first audience (`A1` vs `A3`/`A4`) with owner notes before starting `AX-1` |
| Fewer than 3 people named any waiting job | Recruit outside the owner's circle (same rule as round two) |

---

## 2. Pre-session set-up (dedicated study cluster)

Per [design 0059 Security](../../design/0059-first-users.md#security), **never** let a participant join your personal cluster or trial cluster (`~/OxideSwarm-trial`). Start a dedicated throwaway master with its own directory and state.

1. Assign the next unused label `P1` through `P5` for this round in private offline notes (never commit the name-to-label map). Use a fresh, isolated folder for every round and session — never reuse a personal profile (`~/.oxideswarm`), real project files, or a pre-existing installation directory.
2. Send [participant-guide.md](participant-guide.md) (goals and safety only, no solution commands) and adapt [consent.md](consent.md) beforehand. Wait for explicit consent before starting the timer or running any command.
3. On the facilitator machine (master host), prepare a fresh isolated profile directory for this round and start the dedicated study master (leave the default `--auth both` so the facilitator's local `cluster.secret` can issue invites and approve/revoke members while participants still enrol strictly via one-time invites and per-machine `node.key` — do **not** pass `--auth members` on a fresh master before enrolling an admin key, or `oxideswarm invite` will fail with exit `6`; on `0.0.0.0`, the master creates `cluster.secret` automatically, whereas for a `127.0.0.1` loopback rehearsal run `oxideswarm secret generate --out "$OXIDESWARM_HOME/cluster.secret"` first; add `--p2p --p2p-ticket-file "$OXIDESWARM_HOME/master_ticket.txt"` if the participant is on another network):

```bash
export OXIDESWARM_HOME="$(mktemp -d)"
oxideswarm master --listen 0.0.0.0:<STUDY_PORT> --p2p --p2p-ticket-file "$OXIDESWARM_HOME/master_ticket.txt" --state-dir "$OXIDESWARM_HOME/study-state"
```

On Windows PowerShell (keep `OXIDESWARM_HOME` in a fresh round folder on an NTFS drive such as `C:`, never on an exFAT USB drive and never reusing an existing profile):

```powershell
$env:OXIDESWARM_HOME = Join-Path $env:LOCALAPPDATA "oxideswarm-study-<ROUND>-<PARTICIPANT_LABEL>"
oxideswarm.exe master --listen 0.0.0.0:<STUDY_PORT> --p2p --p2p-ticket-file "$env:OXIDESWARM_HOME\master_ticket.txt" --state-dir "$env:OXIDESWARM_HOME\study-state"
```

4. On the facilitator machine in a second terminal (using the same `OXIDESWARM_HOME`), generate a single-use invite **right before** step 2 (`join`). Note why `ADOPT-1` grants `worker,client` here (whereas the separate Stage 1 pilot of `design 0094` / `APP-6` uses `--roles worker` only): in `ADOPT-1`, the participant themselves runs `oxideswarm submit` during steps 3 and 4.
   - Same LAN (spoken pairing code, [add-a-machine guide](../../guides/add-a-machine.md)):

```bash
export OXIDESWARM_HOME="<FACILITATOR_OXIDESWARM_HOME>"
oxideswarm invite --code --roles worker,client --master <STUDY_MASTER_IP>:<STUDY_PORT> --expires 10m
```

   - Another network (`oxs1-invite:...` via private chat over `--p2p`):

```bash
export OXIDESWARM_HOME="<FACILITATOR_OXIDESWARM_HOME>"
oxideswarm invite --roles worker,client --uses 1 --expires 2h --master <STUDY_MASTER_IP>:<STUDY_PORT> --p2p-ticket-file "$OXIDESWARM_HOME/master_ticket.txt"
```

5. Start the facilitator timer in interactive mode (or use subcommands `init` / `begin` / `end` / `event` / `own-job` from [`scripts/study_timer.py`](../../../scripts/study_timer.py)). Record the exact version reported by the installed binary (`oxideswarm --version`; `0.5.1` for the current kit) and use only the install methods accepted by `study_timer.py` (`readme` or `usb-kit`):

```bash
python3 scripts/study_timer.py run \
  --record <STUDY_OUTPUT_DIR>/<YYYY-MM-DD>-<PARTICIPANT_LABEL>.json \
  --participant <PARTICIPANT_LABEL> \
  --os <PRIMARY_OS_ARCH> \
  --second-os <SECOND_OS_ARCH> \
  --install-method readme \
  --release 0.5.1 \
  --consent
```

---

## 3. Ordered study tasks and what to observe

Give the participant only [participant-guide.md](participant-guide.md) (goals only, no commands), [README.md](../../../README.md) (starting at `#install`, `#quick-start`, and `#add-your-other-machines`), [docs/guides/add-a-machine.md](../../guides/add-a-machine.md), and the temporary `<FACILITATOR_MASTER>` invite when step 2 starts. Keep the solution commands below on the facilitator sheet only; share a hint or solution command only if a step stalls after they ask, and log every hint with `study_timer.py event --kind help --help-level <hint|command|hands_on>`. Do **not** type commands for them unless logging `hands_on` help.

| Step ID (`study_timer.py`) | Participant task | What to observe and log |
|---|---|---|
| `install` | Start from [`README.md#install`](../../../README.md#install) (`v0.5.1` install script `scripts/install.sh` / `scripts/install.ps1` recommended, or manual archive download from the [Releases page](https://github.com/DuongNAD/OxideSwarm/releases), or USB kit if measuring `usb-kit`). Confirm the installed binary version (`oxideswarm --version`). Install script verifies `SHA256SUMS` and runs `gh attestation verify` only when `gh` is installed and signed in — if `gh` is missing or not authenticated, provenance attestation was **not** checked (record provenance as verified only when `gh attestation verify` actually ran and succeeded). Manual archive path handles macOS `xattr -dr com.apple.quarantine` on browser downloads and prints the `PATH` line. | Where they hesitate (install script vs archive download, `PATH` export, missing/unauthenticated `gh` notice, macOS Gatekeeper / Windows SmartScreen). |
| `join` | Redeem the one-time invite into a fresh per-round `OXIDESWARM_HOME` and start `oxideswarm worker --isolation fs`. **Same-LAN spoken code (`invite --code` / `join --code`):** compare the 6-digit pairing check and type `y` directly in the inviter terminal (no separate `members approve` command). **Another network (`oxs1-invite:...` piped into `oxideswarm join`):** facilitator approves in a second terminal with `oxideswarm members approve <PENDING_ID> --code <NNNNNN> --master 127.0.0.1:<STUDY_PORT>`. | Whether `stdin` piping vs argument causes error, UDP `8087` fallback needed (`--pair-host`), `--isolation fs` host error, or approval delay. |
| `first_task` | Confirm worker shows up (`oxideswarm workers --master <STUDY_MASTER_IP>:<STUDY_PORT>`, or omit `--master` after `join` saves it) and run a first check/change verification task with `--wait` on the target machine (e.g. `oxideswarm submit --wait -- hostname` or running a small check/test on the target system). Remind yourself never to paste any printed hostname into notes. | Confusion between master/worker `--master` host or port, missing `--`, misreading `Tasks:` / `Waited:` / `Sum of task times:` (`ADOPT-2` summary). |
| `file_round_trip` | Create a tiny dummy input file `study_in.txt` (`echo study-input > study_in.txt`), submit a task sending `--input study_in.txt`, copying/transforming it to `study_out.txt`, and bringing back `--output study_out.txt --output-dir study_out`. | Difficulty with `--input` syntax, glob/path quoting, `--output-dir` expectation, or Windows `cmd /C` vs Unix `cp`. |
| `own_job` | Try a minimal version of the slow job named during screening (for example a test suite via `--workspace` or a small batch command). Mark skipped if no feasible job exists. | Whether existing flags fit the job (`category`, `ran: yes|no|skipped`) and what stopped them (missing tool probe, environment setup, network denied under `fs+net`). |
| `stop_worker` | Press `Ctrl+C` in the worker terminal to stop cleanly; verify on facilitator master with `oxideswarm workers` that the worker disconnects, then revoke the temporary member key. | Whether `Ctrl+C` exits promptly, whether participant understands the difference between worker exit and revoking membership. |

### Reference and solution commands (facilitator only — do not hand out before a logged hint)

Participant isolation setup (if the participant already has OxideSwarm installed or needs a fresh per-round folder — keep on NTFS on Windows, never exFAT):

```bash
export OXIDESWARM_HOME="$(mktemp -d)"
```

```powershell
$env:OXIDESWARM_HOME = Join-Path $env:LOCALAPPDATA "oxideswarm-study-<ROUND>-<PARTICIPANT_LABEL>"
```

Participant solution commands for `join` and `first_task` (log `--kind help --help-level command` if shared):

```bash
# Same LAN (spoken code):
oxideswarm join --code <SPOKEN_CODE>
# Or across networks (invite token via stdin):
printf '%s\n' "<INVITE_TOKEN>" | oxideswarm join

# Start isolated worker, then verify target check from a second terminal:
oxideswarm worker --isolation fs
oxideswarm workers --master <STUDY_MASTER_IP>:<STUDY_PORT>
oxideswarm submit --wait -- hostname
```

On the facilitator machine (master host) after the participant runs `join` with an `oxs1-invite:...` string (omit this block for same-LAN `invite --code`, which prompts `Approve? [y/N]` directly in the inviter terminal). Always pass `--master 127.0.0.1:<STUDY_PORT>` when `<STUDY_PORT>` is not `8088`:

```bash
export OXIDESWARM_HOME="<FACILITATOR_OXIDESWARM_HOME>"
oxideswarm members pending --master 127.0.0.1:<STUDY_PORT>
oxideswarm members approve <PENDING_ID> --code <NNNNNN> --master 127.0.0.1:<STUDY_PORT>
oxideswarm workers --master 127.0.0.1:<STUDY_PORT>
```

Target command for step `file_round_trip` if the participant gets stuck and asks (`help-level: hint` or `command`):

On a participant machine running macOS or Linux (`bash`):

```bash
echo study-input > study_in.txt
oxideswarm submit --master <STUDY_MASTER_IP>:<STUDY_PORT> --input study_in.txt --output study_out.txt --output-dir study_out --wait -- cp study_in.txt study_out.txt
```

On a participant machine running Windows (`powershell`):

```powershell
Set-Content -Path .\study_in.txt -Value "study-input"
oxideswarm.exe submit --master <STUDY_MASTER_IP>:<STUDY_PORT> --input study_in.txt --output study_out.txt --output-dir study_out --wait --command cmd -- /C copy study_in.txt study_out.txt
```

On the facilitator machine (master host) right after step `stop_worker` (use the approved `<STUDY_MEMBER_ID>` printed by `members list` or `members approve`, not the earlier `<PENDING_ID>`):

```bash
export OXIDESWARM_HOME="<FACILITATOR_OXIDESWARM_HOME>"
oxideswarm workers --master 127.0.0.1:<STUDY_PORT>
oxideswarm members list --master 127.0.0.1:<STUDY_PORT>
oxideswarm members revoke <STUDY_MEMBER_ID> --master 127.0.0.1:<STUDY_PORT>
```

Cleanup reference for Windows participants who ran with `--isolation fs` (revoke temporary ACL grants before deleting the temporary round folder): USB-kit participants run `Uninstall OxideSwarm.cmd` (or `revoke-isolation-acls.ps1` from the USB kit); `install.ps1` / `.zip` participants run `windows/revoke-isolation-acls.ps1`.

---

## 4. When to help and how to note it

1. **Wait silently first.** Do **not** rescue a participant while they are reading the docs or thinking. Let them struggle through typos and doc lookup up to **3 minutes** unless they ask aloud or hit a dead end (for example a missing host firewall prompt or blocked UDP broadcast).
2. **Log pauses without helping.** Whenever the participant stops scrolling/typing for > 20 seconds or re-reads a section visibly confused, log a pause:
   - interactive timer: `p hesitated on macOS xattr line in README`
   - CLI subcommand: `python3 scripts/study_timer.py event --record <REC> --step install --kind pause --note "hesitated on macOS xattr line in README"`
3. **Log every intervention with its level:** whenever you step in (only after they ask or stay stuck > 3 minutes), record an `event` of kind `help` with one of three levels:
   - `hint` — pointed to a section or explained a concept in plain words without naming the exact command (`h hint reminded about stdin pipe rule`).
   - `command` — gave the exact command or flag they should type (`h command gave --pair-host fallback flag`).
   - `hands_on` — typed/fixed something for them on their keyboard or terminal (`h hands_on edited PATH export`).
4. **Effect on `M16`:** Any `help` event (`hint`, `command`, or `hands_on`) during `install`, `join`, or `first_task` sets `m16_unaided_first_result = false` automatically in [`scripts/study_timer.py`](../../../scripts/study_timer.py). Help during `file_round_trip` or `own_job` is logged for UX findings without failing `M16`.

---

## 5. Measures recorded in round one ([design 0059 D8](../../design/0059-first-users.md#d8-measures))

Measures `M1` to `M14` belong to benchmarks and assurance in designs 0056 and 0058. Round one of `ADOPT-1` records `M15` through `M17`:

| ID | Measure | How it is read | Round-one target |
|---|---|---|---|
| `M15` | Time to first result (`install` + `join` + `first_task` minutes) | Timed in [`scripts/study_timer.py`](../../../scripts/study_timer.py) per session | Baseline from round one (working target for a person: 10 minutes) |
| `M16` | Unaided completion | `True` only when `install`..`first_task` complete with zero `help` events | Baseline from round one |
| `M17` | Repeat use within 14 days | Facilitator asks each participant once after 14 days; recorded via `followup` subcommand | Recorded (`yes` / `no` and reason; no target before round two) |

---

## 6. Post-session wrap-up and 14-day follow-up

1. Check that the participant stopped their worker (`Ctrl+C`) and deleted or kept only what they want from the temporary directory; revoke their temporary study member key on your master.
2. Delete the throwaway study master state directory (`rm -rf "$OXIDESWARM_HOME"`) once round-one sessions finish so no study keys remain on disk.
3. Run `python3 scripts/study_timer.py summarize ...` to inspect notes immediately while fresh, verifying zero PII or secret strings exist.
4. Set a calendar reminder 14 days after each session to ask the participant one question ("Did you run a task of your own again in the last 14 days? Why or why not?") and record it with `python3 scripts/study_timer.py followup`.
5. Once at least three round-one sessions have `M15`–`M17` complete, follow [`README.md`](README.md#how-results-become-the-round-one-record) to publish the table in [`docs/design/0059-first-users.md`](../../design/0059-first-users.md#study-records) and apply [design 0059 D4](../../design/0059-first-users.md#d4-a-study-of-first-use-adopt-1)'s priority consequence table:

| Finding in round one | Priority consequence (design 0059 D4) |
|---|---|
| Most of the time goes to `install` and `join` | `ADOPT-3` (install scripts) and `JOIN-2` improvements move ahead of `AX-1` |
| Fewer than half choose a job of `A1` or `A2` at `own_job` | Review first audience with owner before starting `AX-2` |
| Two or more people choose a job outside D1 | Add it to D1 table and make it an `ADOPT-4` guide candidate |
| Nobody runs a task again within 14 days | Record reasons given and review D3 order before starting `ADOPT-3` or `ADOPT-4` |
