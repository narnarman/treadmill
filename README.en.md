# Treadmill

[한국어](README.md) | **English**

A general-purpose engine that takes a mission in one sentence and keeps repeating the same cycle on a git repository: plan, build, experiment, learn. It goes on for as long as its budgets allow.

LLM agents do the work. The engine around them keeps the record, enforces the limits, judges the result and merges. Every change goes in through a branch, a commit, a pull request and a merge. The engine can be killed at any moment and picks up where it was by reading its ledger. Local models and cloud agents are attached in the same way.

This page is the overview. The detailed documents are in Korean for now; commands, configuration keys, messages and code are in English.

## Status

**The loop runs, and there has been no release yet.** What is there:

- **Ledger.** A hash-chained journal is the only source of truth. An iteration resumes after a crash at any point.
- **Limits.** Budgets for time, tokens and cost for each phase, iteration, day and campaign; detection of agents that make no progress; a circuit breaker.
- **Judging.** Gates are commands that decide pass or fail. Experiments report numbers, and a change that makes a number worse is not merged. After each merge the base branch is checked again, and the merge is reverted if it broke something.
- **Forges.** `local` stays on one machine. `github` opens pull requests and waits for the checks of the repository.
- **Agents.** Presets for the Claude Code and Codex CLIs, any other command, and a built-in agent for servers with an OpenAI-compatible API (Ollama, llama.cpp, vLLM).
- **Confinement.** Agents, gates and experiments can run inside bubblewrap, with a list of hosts they may reach and bounds on memory, processor time and tasks. **It has to be switched on. Without it, agents and gates run with the rights of the operator.**
- **Operation.** systemd units, a resident mode, a watchdog, webhooks, reports, several lanes in parallel, several campaigns in one process.

What has not been shown yet: a long campaign against a real GitHub repository, a run of 24 hours, a run with the real CLIs of cloud agents, and operation as a service on a real RHEL with SELinux enforcing. Ten iterations with a real local model have been run, and [what they found](docs/plan/11-milestones.md) has been fixed.

## Try it

You need Linux, Rust 1.89 or newer and git 2.34 or newer. The `github` forge and the built-in agent also need curl.

```
cargo build --release
packaging/smoke.sh target/release/treadmill
```

The second command makes a small repository in a temporary directory and runs one iteration on it with stand-in agents. It uses no model and no network, and takes a few seconds.

To attach your own repository, put a `treadmill.toml` on its base branch:

```toml
version = 1

[campaign]
name = "demo"

[merge]
mode = "review"            # the engine prepares changes, a person merges them

[sandbox]
kind = "bwrap"             # needs bubblewrap

[executor.agent]
preset = "claude-code"
writable = ["~/.claude"]   # the home directory is empty inside the sandbox

[[gate]]
name = "test"
run = "make test"
```

and the mission in `.treadmill/MISSION.md` beside it. Then:

```
treadmill init --campaign demo --mission "One sentence" --repo /path/to/repo.git
treadmill doctor --campaign demo
treadmill tick --campaign demo --max-iterations 1
treadmill status --campaign demo
```

`doctor` says what is missing on this machine. Begin with a repository you can throw away, and read [SECURITY.md](SECURITY.md) before you let the engine merge by itself (`mode = "auto"`).

## Principles

1. Only the campaign is endless. Everything below it is finite.
2. The engine enforces. It does not ask the agent nicely.
3. Whoever makes a change does not judge it.
4. Waiting is recorded state, not a process.
5. A person can stop it at any time.

## Documents

- [Command guide](docs/guide/cli.md), [operations](docs/ops/README.md), [running it safely](docs/security/README.md) (Korean)
- [Design documents](docs/plan/README.md) (Korean)
- [Contributing](CONTRIBUTING.md), [reporting a vulnerability](SECURITY.md)

## License

[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option (`MIT OR Apache-2.0`).

Unless you state otherwise, any contribution that you submit for inclusion in this repository, as defined in the Apache-2.0 license, is dual licensed as above, without additional terms or conditions.
