# Target-Build Bring-Up: Development Cycle and Review

This is how any number of contributors run a project-authorized target build on BetterXen, turn what they find into pull requests, and review each other's work. It applies [AGENTS.md](../../AGENTS.md) Sections 5–7, the clean-room and provenance rules in [CONTRIBUTING.md](../../CONTRIBUTING.md), and [docs/legal.md](../legal.md). It adds no new permissions.

## Authorization is recorded, not assumed

AGENTS.md §6 allows evidence from *project-authorized* target builds, but it does not define who authorizes a build or how. Until a governance change defines that, this procedure requires a **recorded authorization**:

- **Before any target-build work,** a contributor writes an authorization note in the team's private evidence store (see "Evidence"). The note covers:
  - the build;
  - the evidence class: target-build observation, or authorized SDK documentation;
  - the maintainer who approved it;
  - how the contributor obtained the build or documentation lawfully, under terms that permit the inspection;
  - the confirmation that the work needs no decryption or circumvention of security, DRM, licensing or activation controls.
- **Maintainer approval alone is not enough** (CONTRIBUTING.md). If any of these points is unknown, the build is not used.
- **The note's ID goes into every PR and every review** that relies on that evidence.

## Roles

- **Bring-up keeper.** One person keeps a running branch (for example `bringup/<topic>`). It merges the open fix branches, so the title can be run end to end. This branch is never proposed for `main`. The role can rotate.
- **Author.** Turns one finding into one single-track PR.
- **Reviewer.** Anyone other than the author whose own recorded authorization covers the same evidence class. The reviewer re-derives the contract from their own authorized source, never from the author's copies, notes or binaries. Someone who has accessed leaked or confidential material does not review (CONTRIBUTING.md).
- **Merger.** A maintainer other than the original author (AGENTS.md §7).

Work is organised by **area**, not by person. Areas follow the tracks in [parallel-tracks.md](../architecture/parallel-tracks.md): memory and storage, D3D12, XG, runtime and audio, shaders, tests and tooling. Each contributor claims an issue in an area. As more people join, an area takes more claims, but its file scope stays the same.

## Cycle

1. **Measure on the bring-up branch.** Run the title only through the offline-run procedure below. Find the first blocker with BetterXen's own diagnostics.
2. **Record the evidence privately,** under an evidence note ID.
3. **Open an issue** for the blocker. Name the API or contract. Do not name the title.
4. **Fix it on a track branch off `main`.** Stay within the issue's file scope. Add or update a synthetic conformance test for every contract the fix relies on.
5. **Open a PR** using the template below. The bring-up keeper merges the branch into the bring-up branch so that later blockers can be found.
6. **Review independently** (see "What a reviewer does").
7. **Merge and re-sync.** After a merge, the bring-up keeper rebases the bring-up branch on `main`.

### Bring-up checkpoints

These checkpoints describe how far a target build gets. They are **not** milestone status: milestones, their exit gates and the status vocabulary are defined only in [docs/roadmap.md](../roadmap.md) (M0–M6). A checkpoint can serve as evidence for a roadmap exit gate only where that gate says so.

1. **Starts:** reaches its first graphics device.
2. **Presents:** presents its first frame, whatever it contains.
3. **Frame loop:** keeps presenting for a recorded duration.
4. **Rendered content:** presents pixels produced by its own shaders (needs the M2/M3 shader work).
5. **Interactive:** reaches a menu that accepts input.

Each PR states which checkpoint it affects, and the measured result before and after.

## PR description template

```text
Contract:      the derived facts (sizes, offsets, slot orders, flags, units, return values)
Source:        "authorized SDK documentation" and/or "target-build observation";
               never quote header or documentation text, never name the title or build
Authorization: authorization note ID
Evidence:      evidence note ID(s)
Reproduce:     the BetterXen commit, bx-cli options, BX_* switches and log events a reviewer checks
Test:          the conformance test that asserts the contract, and how its expected
               values were derived independently of the implementation
Checkpoint:    the checkpoint this affects, with the measured result before and after
```

## What a reviewer does

The reviewer re-derives the contract and does not rely on the PR's conclusions (AGENTS.md §5).

1. **Documentation facts.** Compile a local probe against their own authorized headers and print the sizes, offsets and constants. Probes and their output stay outside this repository.
2. **Title behaviour.** If the fix depends on how the title uses an API (for example, units it stores or flags it passes), check this in their own analysis, under their own authorization.
3. **Title run.** Run the PR branch merged into the bring-up branch, using the offline-run procedure, and confirm the stated before-and-after result.
4. **Checks.** Run the AGENTS.md §8 checks. Confirm that the conformance test's expected values do not come from the code under test.
5. **Post the review.** Say what was re-derived and what was run, without proprietary details, and cite the note IDs.

## Offline-run procedure

Every title run must be unable to reach the network, because some titles upload crash dumps. The run is wrapped in a macOS sandbox profile that denies outbound IP traffic. Apple marks `sandbox-exec` as deprecated, but it still enforces profiles on current macOS; if it stops working, do not run the title until a replacement is documented here.

Copy these commands, filling in the bracketed values. Record the BetterXen commit (`git rev-parse HEAD`) and these exact commands in the evidence note.

```sh
CX=/Applications/CrossOver.app/Contents/SharedSupport/CrossOver
BOTTLE=<bottle name>
PREFIX="$HOME/Library/Application Support/CrossOver/Bottles/$BOTTLE"
PROFILE='(version 1)(allow default)(deny network-outbound (remote ip))'

# 1. Stop the bottle's wineserver. A wineserver started outside the sandbox would
#    serve the title outside it.
env -i HOME="$HOME" PATH=/usr/bin:/bin WINEPREFIX="$PREFIX" "$CX/bin/wineserver" -k
env -i HOME="$HOME" PATH=/usr/bin:/bin WINEPREFIX="$PREFIX" "$CX/bin/wineserver" -w

# 2. Confirm the profile blocks outbound traffic. This must print BLOCKED; otherwise stop.
sandbox-exec -p "$PROFILE" /usr/bin/curl -sS -m 5 https://example.com >/dev/null 2>&1 \
  && echo REACHABLE || echo BLOCKED

# 3. Run the title inside the same profile. Every process it starts, including the new
#    wineserver, inherits the sandbox.
env -i HOME="$HOME" USER="$USER" TMPDIR="$TMPDIR" PATH=/usr/bin:/bin:/usr/sbin:/sbin \
  BX_TRACE_D3D=0 BX_NULL_RENDER=1 BX_PRESENT_DUMP='Z:\<frames folder>' BX_INPUT_SCRIPT=A@40,A@50 \
  sandbox-exec -p "$PROFILE" target/debug/bx-cli run --inherit-env \
    --bottle "$BOTTLE" --backend d3dmetal --profile <profile> \
    --log <run>.jsonl --shims build-shims/bin --exe <path to the title executable>
```

**Why `env -i` with `--inherit-env`:** `bx-cli run` normally clears the guest environment to a fixed allowlist (AGENTS.md §3), and that allowlist has no `BX_*` diagnostic switches. Here `env -i` builds an environment that contains only the listed variables, and `--inherit-env` passes exactly that to the guest. Host credentials and other variables still never reach it.

**Confirming that the title stayed offline.** Run a guest-side probe that tries an outbound connection the same way. It must fail inside the sandbox and succeed outside it. The probe and its output belong in the evidence note.

Everyone uses the same pinned environment: the BetterXen commit, the CrossOver version, the macOS version and the `bx-cli` profile. A result is reported together with that environment.

## Diagnostics

All switches are off unless set, and none changes behaviour beyond what its row says. Only switches that exist on `main` are listed. Switches from open PRs are added here when those PRs merge.

| Switch | Where | Effect |
| --- | --- | --- |
| `BX_TRACE_D3D=1` | `d3d12_xs` | Logs every D3D12 call |
| `BX_NULL_RENDER=1` | `d3d12_xs` | Pipelines that cannot be built become null pipelines; their draws and dispatches are skipped and logged |
| `BX_PRESENT_DUMP=<folder>` | `d3d12_xs` | Writes presented frames as BMP files, every Nth present (`BX_PRESENT_DUMP_EVERY`, default 64) |
| `BX_XMEM_TRACE=1` | `xmem` | Logs physical page allocations, frees and mappings |
| `BX_INPUT_SCRIPT=<presses>` | `GameInput` | Scripted gamepad presses for unattended runs, without window focus: comma-separated `BUTTON@SECONDS` (`A@40,DOWN@50.5,A@52`), each held 300 ms, timed from the first gamepad reading. Buttons `MENU VIEW A B X Y UP DOWN LEFT RIGHT`. Each press is logged (`input_script`), and so is each entry that cannot be read |
| `BX_CONTINUE_ASSERTS=1` | `bx_runtime_veh` | Steps over an `int3` in the title's own executable (a continuable assert) instead of letting it reach the title's crash reporter. Each address is logged once (`assert_continued`), so the report still lists every assert. Use it to get past a known assert to the next blocker, and say so in the evidence |

Their output can contain title addresses and file names, so it goes only into the private evidence store.

## Evidence

Logs, addresses, decompiled output, screenshots and authorization notes live in the team's private evidence store, outside this repository. PRs and reviews refer to them by note ID only.

## What never enters the repository

CONTRIBUTING.md (clean-room and provenance) and docs/legal.md set the rules. For target-build work in particular, never commit or post:

- SDK header or documentation text;
- the title's name or file names;
- identifiers derived from the title or build: its hashes, addresses or raw logs;
- decompiled code or disassembly;
- screenshots of the title;
- personal paths.

Hashes that record the provenance of third-party code (`THIRD_PARTY_NOTICES.md`, `docs/research/upstream-registry.md`) are not affected. Contracts are recorded as derived facts only.
