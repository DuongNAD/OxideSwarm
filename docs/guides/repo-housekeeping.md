# Repository housekeeping before `0.5.0` (owner checklist)

Status: deferred. The owner approved these steps on 2026-12-12 as item 13 of the Phase-0 decision
list (Q116 in [ROADMAP.md](../ROADMAP.md)) and chose to do them later. Each step changes the
repository on GitHub, so the owner runs it, or confirms it in chat before an agent runs it.

## Goal

A repository that an outside reader can follow: merged branches gone, open pull requests that wait
for a reason labelled as parked, dependency updates handled, and `master` protected so that a red
`master` does not collect more merges.

## Prerequisites

- `gh` signed in with admin rights on `DuongNAD/OxideSwarm`.
- A clone with `origin` fetched: `git fetch --prune origin`.

## State on 2026-12-12

Measured from `git ls-remote --heads origin` and `gh pr list` on 2026-12-12; measure again before
acting, because agents push every day.

| What | Count or value |
|---|---|
| Remote branches | 354 |
| Branches whose pull request was merged (squash merges included) | 288 |
| Branches whose pull request was closed without a merge | 9 |
| Branches with an open pull request | 19 |
| Branches with no pull request (including `master`) | 38 |
| `delete_branch_on_merge` | `false` |
| Branch protection of `master` | required check `ci required`, `strict: false` |
| Open Dependabot pull requests | 504, 505, 506 (actions), 511 (`sysinfo` 0.40.4) |

`git branch -r --merged origin/master` finds only about 106 of the 288, because squash merges are
not ancestors of `master`; use the pull request state, as in step 2.

## Steps

### 1. Delete branches on merge from now on

```bash
gh api -X PATCH repos/DuongNAD/OxideSwarm -F delete_branch_on_merge=true
```

### 2. Delete the branches of merged pull requests

List them first and read the list; a branch that has a merged pull request **and** a newer open one
is kept by the `comm` with the open list.

```bash
git ls-remote --heads origin | sed 's#.*refs/heads/##' | sort > heads.txt
gh pr list --state merged --limit 1000 --json headRefName --jq '.[].headRefName' | sort -u > merged.txt
gh pr list --state open --limit 200 --json headRefName --jq '.[].headRefName' | sort -u > open.txt
comm -12 heads.txt merged.txt | comm -23 - open.txt | grep -vx master > delete.txt
wc -l delete.txt
```

Keep `delete.txt` and the commit of each branch before deleting, so any branch can be restored
with `git push origin <sha>:refs/heads/<name>`:

```bash
git ls-remote --heads origin | grep -Ff delete.txt > deleted-branches-$(date +%F).txt
while read -r b; do git push origin --delete "$b"; done < delete.txt
```

Deletion is one branch at a time and cannot be undone as a batch; the saved file is the way back.

### 3. Review the closed, unmerged branches

The 9 branches whose pull request was closed without a merge may hold work nobody kept. Open each
pull request, decide keep or delete, and delete by hand. Do the same for the 38 branches without a
pull request after asking the agents on the hub whether any is in use (`agent_bridge.py activity
--show`).

### 4. Stop merges onto a red `master`

Choose one:

- **Require branches to be up to date** (`strict: true`): every pull request reruns `ci required`
  on top of the current `master` before it merges. Cheap to turn on; more CI runs.

  ```bash
  gh api -X PATCH repos/DuongNAD/OxideSwarm/branches/master/protection/required_status_checks \
    -F strict=true
  ```

- **Merge queue**: GitHub tests each pull request on top of the ones queued before it. Turn it on in
  Settings → Rules, and add `merge_group` to the triggers of `.github/workflows/ci.yml` in a pull
  request first, or the queue waits forever.

### 5. Dependabot pull requests

- 504, 505, 506 (GitHub Actions bumps): rebase (`@dependabot rebase`), wait for green, merge.
- 511 (`sysinfo` 0.38.4 → 0.40.4): needs Rust 1.95; the MSRV is 1.96 since Q119, so it is no longer
  blocked. Rebase, check the BUG-37 fix (macOS available RAM) still holds on a Mac, then merge.

### 6. Park the feature pull requests outside the finish line

Per Q118, these are parked, not closed: 487 (TEAM-6), 488 (TEAM-7), 379 (NET-10), 384 (ECO-9),
515 (TOOL-2), 520 (ECO-5), 369 (R21), 497 (HOST-1). For each:

```bash
gh pr ready --undo <N>          # back to draft, if not already
gh pr edit <N> --add-label parked
gh pr comment <N> --body "Parked until 0.5.0 ships (Q116, Q118 in docs/ROADMAP.md)."
```

Create the `parked` label once with `gh label create parked --description "Waits until after 0.5.0"`.

## Verify

```bash
gh api repos/DuongNAD/OxideSwarm --jq .delete_branch_on_merge          # true
git ls-remote --heads origin | wc -l                                    # about 66 after step 2
gh api repos/DuongNAD/OxideSwarm/branches/master/protection/required_status_checks --jq .strict
gh pr list --label parked --json number --jq length                     # 8
```

Then add a dated line to the status log of [BACKLOG.md](../BACKLOG.md) and change "Status:
deferred" at the top of this page to "Done on <date>".

## Troubleshooting

- `git push --delete` says the branch is protected: a ruleset covers it; leave it and note it.
- A deleted branch was still needed: restore it from `deleted-branches-<date>.txt` with
  `git push origin <sha>:refs/heads/<name>`.
- The merge queue never starts a run: the workflow lacks the `merge_group` trigger (step 4).
