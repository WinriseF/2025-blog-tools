# WinriseF Version Control Bridge V2

Version Control V2 is a local-first, read-mostly protocol exposed by the portable WinriseF Toolbox Agent. It is independent from Transfer Bridge V3. Git never contacts a remote; SVN history contacts its repository only after the explicit native confirmation described below.

## Launch and transport

- Launch URI: `winrisef://launch?returnUrl=...&nonce=...&feature=version-control`.
- Callback fragment marker: `winrisef-version-control=1`.
- Endpoint: pinned WebTransport on `127.0.0.1` at `/winrisef/version-control/v2`.
- The exact browser Origin and one-time 128-bit launch token are required.
- The control stream uses big-endian `u32 length + JSON`, with a hard 64KiB JSON limit.
- A second launch while any Agent feature owns the per-user mutex returns `error=agent_busy` through the callback.

## Control messages

The first message is `hello` with protocol version `2` and the one-time launch token. Supported commands are `select-repository`, `open-repository-candidate`, `connect-history`, `close-repository`, `get-repository-overview`, `refresh-repository`, `get-history-page`, `get-directory-page`, `open-repository-file`, `open-diff`, `get-diff-files-page`, `open-file-preview`, `prepare-export`, `confirm-export`, and `cancel-export`.

Every request after hello has a numeric `requestId`. Repository, diff, file, revision, and export references are created or validated by the Agent. The browser cannot submit an absolute filesystem path; repository tree and source requests accept only validated repository-relative paths. SVN accepts `empty` as revision 0, decimal `r<N>` commit IDs, and the working tree only as the right-hand revision; stash, index, malformed IDs, and a left-hand working tree are rejected instead of being reinterpreted. History and file pages are reduced until their serialized response fits the control-frame budget.

`prepare-export` sends file selection as `{ mode: include|exclude, ranges: [[startId, endId], ...] }` with sorted, non-overlapping inclusive ranges. The browser chooses the shorter include/exclude representation, and the Agent expands and validates it against the authorized Diff. This keeps the normal all-files and directory-selection cases within the control-frame budget without accepting arbitrary paths.

### Repository tree and current source

`get-directory-page` reads one directory from the already selected repository. The request is:

```json
{
  "type": "get-directory-page",
  "requestId": 1,
  "repositoryId": "opaque-repository-id",
  "path": "src/lib",
  "skip": 0,
  "limit": 96
}
```

`path` is repository-relative and uses `/` separators. The empty string selects the repository root. Absolute paths, drive prefixes, `..`, and symlink components are rejected. Filesystem directory enumeration omits `.git` and `.svn` entries. `limit` is clamped to `1..=128`, and the returned page can be shortened again to keep the serialized response below the control-frame budget. The result is:

```json
{
  "items": [
    {
      "name": "renderer.ts",
      "path": "src/lib/renderer.ts",
      "kind": "file",
      "size": 4096,
      "isBinary": false
    }
  ],
  "nextSkip": 1,
  "hasMore": false
}
```

`kind` is one of `file`, `directory`, `symlink`, or `submodule`. `size` is present only for regular files. `isBinary` is an early extension-based hint for the browser UI; it does not replace the source validation performed when a file is opened. Git working trees and SVN working copies enumerate their current filesystem contents. A bare Git repository enumerates the current `HEAD` tree and can report Git symlinks and gitlinks as metadata entries.

`open-repository-file` opens current source content rather than a revision-to-revision Diff. The request contains `repositoryId` and the same validated repository-relative `path`:

```json
{
  "type": "open-repository-file",
  "requestId": 2,
  "repositoryId": "opaque-repository-id",
  "path": "src/lib/renderer.ts"
}
```

The control response acknowledges the request with `{ "stream": true, "originalBytes": 0, "modifiedBytes": N }`, followed by the standard Agent-to-browser preview stream. The file content is sent as the `modified` UTF-8 side; the `original` side is empty. Current source reads are limited to 2 MiB, reject NUL/binary content and invalid UTF-8, and do not follow symlinks. Directories, symlinks, entries classified as submodules, missing paths, and oversized files do not produce source content. Use `open-file-preview` for Diff or conflict perspectives.

Diff sessions keep one bounded metadata record per changed path and the Agent retains at most three sessions. The Agent locates `svn.exe` once per process; `svn info --xml` validates that executable and identifies the selected working copy. A working-copy Diff combines `svn status --xml --verbose` for worktree-only/conflict metadata with `svn diff --summarize` for authoritative A/M/D/property metadata and node kinds, including deleted directories. Historical comparisons use only the summary. Each SVN Diff runs one complete `svn diff --git` and incrementally parses its stdout through a fixed 64KiB read buffer; the Agent never reconstructs the complete command output. Text-hunk counters and binary metadata remain complete, while an individual Patch body retains at most 2MiB and the three-range Patch cache retains at most 32MiB. Malformed byte sequences are replaced only in retained review text, so one non-UTF-8 file cannot fail the whole workspace. Unversioned files receive only an 8KiB NUL-byte probe while Diff metadata is built; their complete body is read only when that file is previewed. `refresh-repository` invalidates worktree-sensitive status, summary, Patch, and source caches. Commit-to-commit comparisons do not read or attach current worktree status. Closing the control session invalidates repository state and cancels any active export.

## Preview stream

`open-file-preview` includes `mode: patch|full`, acknowledges on the control stream, then opens an Agent-to-browser unidirectional stream:

```text
u32 metadataLength
metadata JSON { requestId, originalBytes, modifiedBytes, contentType, perspective }
original UTF-8 bytes
modified UTF-8 bytes
```

Patch mode is the default SVN review path. It streams the retained per-file Patch in `original` and leaves `modified` empty. A Patch body not resident in the global cache starts one path-scoped `svn diff` only when that file is opened; the result then enters the Diff Session preview cache. Patch mode never starts `svn cat`. The browser renders only hunk context and changed lines with real old/new line numbers; omitted spans are placeholders. Patch decoding is lossy by design so malformed bytes remain inspectable without aborting unrelated files.

Full mode is limited to 2MiB per side. NUL/binary and oversized files do not produce full source bodies; malformed UTF-8 is decoded with replacement characters. Symlinks expose the link value and are not followed. LFS pointer files remain pointers.

SVN loads the two historical source sides concurrently on a preview cache miss. Complete source bodies use a repository-scoped LRU cache bounded to 64 entries and 32MiB, keyed by revision and relative path. Immutable revision entries survive a worktree refresh; working-copy entries are removed. Diff sessions keep their smaller rendered-preview cache so reopening the same file does not rebuild strings or start another command.

## Export exception

Git inspection is read-only. Export is an explicit user-owned filesystem write selected through the native save dialog. `prepare-export` returns only an opaque target ID and whether the target is inside the repository. Inside targets require `allowInsideRepository=true`. The Agent writes a same-directory temporary file, syncs it, atomically replaces the chosen target, and cleans the temporary file on cancellation or failure. SVN advertises export as unavailable until a backend-specific patch/export contract is added. Export completion does not expose the absolute path to the browser.

Native GitPatch export rebuilds the libgit2 Diff once, indexes deltas by path, and emits selected patches one file at a time. A native patch does not require loading both complete source bodies; conflict/fallback patches load them within the normal export limit.

## Limits and exclusions

- Preview: 2MiB per side.
- Export: 32MiB per side, one file at a time.
- Binary files are metadata-only and cannot be selected for export.
- No checkout, switch, fetch, pull, push, stage, commit, restore, reset, or stash mutation.
- Git and SVN are separate backend implementations. SVN calls the system `svn.exe` directly with `--non-interactive --no-auth-cache`; it never reads `.svn/wc.db`, invokes a shell, recurses externals, or enables `svn+ssh://` tunnels.
- Ordinary SVN stdout and stderr are drained concurrently under a 45-second command deadline and 16MiB stdout ceiling. Complete `svn diff --git` uses a separate 120-second deadline and 512MiB streamed-processing ceiling; that ceiling is counted, not allocated. A timeout, read failure, or processing overflow terminates the child immediately. Retained Patch memory remains bounded independently of the processing ceiling.
- SVN history requires the explicit `connect-history` command and a native confirmation before the Agent contacts the repository URL. SVN history is rendered as a single parent lane and never as a fabricated Git DAG.
- The vendored libgit2 build excludes SSH, HTTPS, and OpenSSL features because the Git backend never contacts a remote.
