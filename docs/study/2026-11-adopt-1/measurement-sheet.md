# Measurement Sheet — `ADOPT-1` Round-One Study (`M15`–`M17`)

Fillable offline measurement template for the facilitator (owner) to record round-one `ADOPT-1` sessions on `v0.5.1` ([design 0059 D4 & D8](../../design/0059-first-users.md#d4-a-study-of-first-use-adopt-1)).

- **Status:** **Planned** (blank template; contains zero results).
- **Privacy rule:** Keep the real-name-to-label (`P1`–`P5`) mapping offline only. Never record real names, OS usernames, hostnames, IP addresses, invite codes, pairing codes, `cluster.secret`, `node.key`, or file contents here or in git.
- **Automated twin:** Running [`scripts/study_timer.py`](../../../scripts/study_timer.py) produces JSON records whose `summarize --format markdown` output matches Section 2 below. Fill this sheet by hand only if timing without `study_timer.py`, or copy the `summarize` output here before pasting into [`docs/design/0059-first-users.md`](../../design/0059-first-users.md#study-records).

---

## 1. Pre-study screening tally (10–20 people, before any install)

Question asked: *"In the last week, did you wait more than five minutes for your computer to finish something? What was it?"*

| Job category | Count | Notes (anonymized, no names) |
|---|---|---|
| Rust / C / C++ / mobile build or test suite | | |
| Python / Node.js test or data batch | | |
| ML / GPU / local language model run | | |
| Video transcode / 3D render / audio transcription | | |
| Other waiting job (describe category only) | | |
| None / no job waited > 5 min (not invited) | | |
| **Total screened** | | |

**Screening gate (design 0059 D4):**
- [ ] Most named jobs are slow builds or tests → proceed with round one (`A1`/`A2`).
- [ ] Most named jobs need a GPU or language model → review first audience before `AX-1`.
- [ ] Fewer than 3 people named any waiting job → recruit outside owner's circle.

---

## 2. Session measurements (`M15`, `M16`, `M17`)

Hand-out kit used: `v0.5.1` (`scripts/install.sh` / `scripts/install.ps1`, official release archive, or USB kit built with `v0.5.1` `oxideswarm usb create`). Record the exact release printed by `oxideswarm --version`, and record build-provenance verification as checked only when `gh attestation verify` actually ran and succeeded (when `gh` is missing or not signed in, only `SHA256SUMS` was verified).

| Label | Date (`YYYY-MM-DD`) | Primary OS / arch | Second OS / arch | Install method (`readme` / `usb-kit`) | Release | Consent (`yes`) | `install` (min) | `join` (min) | `first_task` (min) | `M15` total (`install`+`join`+`first_task`, min) | `M16` unaided (`yes`/`no`, 0 help in steps 1–3) | `file_round_trip` (min) | `own_job` category & ran (`yes`/`no`/`skipped`) | `M17` day-14 repeat use (`yes`/`no`) & reason |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| `P1` | | | | | `0.5.1` | | | | | | | | | |
| `P2` | | | | | `0.5.1` | | | | | | | | | |
| `P3` | | | | | `0.5.1` | | | | | | | | | |
| `P4` | | | | | `0.5.1` | | | | | | | | | |
| `P5` | | | | | `0.5.1` | | | | | | | | | |

**Round-one summary (fill after >= 3 sessions complete day-14 follow-up):**
- `M15` median / min / max (minutes; working target: `<= 10` min): `___ / ___ / ___`
- `M16` unaided completion (`unaided / total`): `___ / ___`
- `M17` 14-day repeat use (`yes / total`): `___ / ___`

---

## 3. Friction and help log (anonymized)

Log every pause (`> 20 s`) and every intervention (`hint`, `command`, `hands_on`). Any `help` during `install`, `join`, or `first_task` sets `M16 = no`.

| Label | Step (`install` / `join` / `first_task` / `file_round_trip` / `own_job` / `stop_worker`) | Kind (`pause` / `help`) | Help level (`none` / `hint` / `command` / `hands_on`) | Anonymized observation (no names, hosts, IPs, or secrets) | Follow-up (`docs` / `BUG-id` / none) |
|---|---|---|---|---|---|
| `P1` | | | | | |
| `P2` | | | | | |
| `P3` | | | | | |
| `P4` | | | | | |
| `P5` | | | | | |

---

## 4. Post-session cleanup check (per session)

- [ ] Participant pressed `Ctrl+C` and confirmed worker disconnected (`oxideswarm workers`).
- [ ] Facilitator revoked the participant's temporary study member key (`oxideswarm members list` → `oxideswarm members revoke <STUDY_MEMBER_ID>`).
- [ ] On Windows `--isolation fs` runs, participant revoked temporary toolchain ACLs (`windows/revoke-isolation-acls.ps1` or USB `Uninstall OxideSwarm.cmd`) before deleting temporary `OXIDESWARM_HOME`.
- [ ] Throwaway study master state directory deleted once round one finishes.
- [ ] Day-14 follow-up reminder scheduled for `M17`.
