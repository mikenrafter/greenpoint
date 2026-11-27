# greenpoint

Greenpoint runs a command and commits selected paths when the command starts passing after a failure.

It is a trial tool for the green phase of a test slice. Each checkpoint records the passing change in Git while keeping edits from other slices out of the commit.

## Build

On Linux with Nix, run this from the crate directory.

```sh
nix shell nixpkgs#cargo nixpkgs#rustc nixpkgs#gcc -c cargo build --locked
```

Without Nix, run `cargo build --locked` with Rust 1.89 or later and a C linker. Git must be on PATH at runtime.

## Run a command

Run Greenpoint from the Git worktree. Replace `greenpoint` with the path to the built binary if it is outside PATH.

```sh
greenpoint run --path src --log /tmp/slice-events.jsonl \
  --trailer 'Test-Phase: green' -- cargo test
```

Run the same command again after fixing a failing test. `--path` accepts repeatable literal files or directories below the repository root. Use absolute paths or paths relative to the caller's directory, with no `..` components. `--message` defaults to `greenpoint: tests pass`. Repeat `--trailer 'K: V'` to append more trailer lines. Git uses its configured author and hooks.

`run` exits 0 on a passing command, 1 on a failing command, and 2 on a Greenpoint error. `--quiet` suppresses the child command's output. `--dry-run` updates the state and optional event log without staging or committing and allows omitting `--path`.

## Watch files

```sh
greenpoint watch --path src --watch . --ext rs --ext toml -- cargo test
```

`watch` runs the command once at startup, then on any matching file creation, modification, or deletion detected by comparing snapshots. It polls every 500 milliseconds by default. Set `--interval-ms` to change that. Without `--ext`, it checks all regular files. The scan skips `.git`, `target`, the active Git directory, symlinks, and the configured event log.

## State and events

| Before | Command passes | Command fails |
| --- | --- | --- |
| Unknown | Passing, establish a baseline | Failing, log transition |
| Passing | Passing | Failing, log transition |
| Failing | Passing, commit owned changes | Failing |

Each worktree stores state in `$(git rev-parse --git-dir)/greenpoint/state`. A missing or corrupt state starts as Unknown. A rejected commit leaves the state Failing so the next passing run retries. A clean owned scope or a dry run moves to Passing without a commit. Finish evaluating one command per worktree before starting the next. A concurrent evaluation receives exit status 2.

`--log FILE` appends one JSON line for every step. Its fields are `time` (RFC 3339 UTC), `state_before`, `state_after`, `outcome`, `action`, `sha`, and `exit_code`. The action records the transition's intent. A skipped or rejected commit has a null SHA. A command terminated by a signal has a null exit code.

## Credits

The idea comes from [savepoint](https://github.com/NamtaoProductions/savepoint) by Namtao Productions.

## License

MIT. See the [repository license](../../LICENSE).
