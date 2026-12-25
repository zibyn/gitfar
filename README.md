# gitfar

[![CI](https://github.com/zibyn/gitfar/actions/workflows/ci.yml/badge.svg)](https://github.com/zibyn/gitfar/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/zibyn/gitfar)](https://github.com/zibyn/gitfar/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

Server-side, read-only code search for remote Git repositories, built for AI agents. Agents use a CLI (or MCP) to search remote code as if it were a local checkout — nothing is cloned on the user's machine.

```console
$ gitfar grep https://github.com/acme/repo 'fn main' src/
src/main.rs:12:fn main() {
```

## Features

- **Familiar primitives.** `read`, `grep`, `list`, `log`, `show`, `blame` mirror `sed -n`, `rg -n`, `ls`/`find` and `git log/show/blame`, with output identical to local git.
- **Reproducible.** Every result carries the resolved commit SHA; results by SHA never change, branches refresh on a TTL.
- **Built for agents.** Bounded output with continuation cursors, stable exit codes, and a remote MCP endpoint for Claude Code and other MCP clients.
- **Self-hosted, single organization.** One `gitfard` instance with a persistent cache, allowlist/denylist, scoped client tokens, and HTTPS credentials for private repos.
- **Operable.** Hot reload on SIGHUP, Prometheus metrics, ready-made alert rules.

## Quick start

Run the server (see [docs/deploy.md](docs/deploy.md) for configuration, TLS and tokens):

```sh
docker pull ghcr.io/zibyn/gitfard:v0.1.1
docker volume create gitfar-cache
docker run -d --name gitfard \
  -v gitfar-cache:/var/lib/gitfar \
  -v "$PWD/gitfard.toml:/etc/gitfar/gitfard.toml:ro" \
  -p 127.0.0.1:8080:8080 -p 127.0.0.1:9090:9090 \
  ghcr.io/zibyn/gitfard:v0.1.1
docker run --rm ghcr.io/zibyn/gitfard:v0.1.1 token new --id alice-laptop
```

Start from [`deploy/gitfard.toml`](deploy/gitfard.toml), paste the printed `[[client_tokens]]` entry into it, and `docker kill -s HUP gitfard`.

Install the client: download `gitfar` (linux x86_64) from [Releases](https://github.com/zibyn/gitfar/releases), or `cargo install --locked --git https://github.com/zibyn/gitfar gitfar`.

```sh
export GITFAR_URL=https://gitfar.example.com
export GITFAR_TOKEN=gfr_…
gitfar whoami
```

## Usage

```sh
gitfar read  <repo> <path>          [--rev R] [--start-line N] [--end-line M]
gitfar grep  <repo> <pattern> [path…] [-i] [-F] [-l] [-c] [-A/-B/-C N] [--include G]
gitfar list  <repo> [path]          [--glob G] [--max-depth N] [--type T]
gitfar log   <repo> [path…]         [--max-count N] [--since D] [--author A] [--grep P]
gitfar show  <repo> <rev> [path…]
gitfar blame <repo> <path> --start-line N --end-line M
gitfar search <query> [--mode M] [--repo R]… [--lang L] [--path-prefix P] [--k N] [--prefer implementation|tests]
```

`<repo>` accepts any URL form (`https://…`, `git@host:path`, `host/path`). Truncated results print a cursor; continue with `gitfar <primitive> --cursor <next>`. `--json` prints the full response object. See `gitfar <command> --help` and [spec §5](docs/spec/v1.md#5-cligitfar) for exit codes.

### Cross-repository search

When the server configures `[search].repos`, `gitfar search` and the MCP `search_code` tool rank snippets across indexed repositories. Use them to find clues, then read a hit back at its own resolved commit:

```sh
# Find clues across indexed repositories.
gitfar search 'E_0042_00_07' --lang rust --path-prefix src --k 8

# Each hit prints repo, path, line range and its full resolved_commit; read it back at that commit.
gitfar read example.com/acme/alpha src/retry.rs \
  --rev 0123456789abcdef0123456789abcdef01234567 --start-line 12 --end-line 20

# Cross-repository search is ranked discovery, not exhaustive. For complete or regex results at any rev, use single-repo grep.
gitfar grep example.com/acme/alpha 'retry' src/ --rev main
```

In MCP, call `search_code` with `{"query": "E_0042_00_07", "lang": "rust"}`, then call `read` with the hit's `repo`, `rev` = `resolved_commit`, `path`, `start_line` and `end_line`. `gitfar search --json` prints the full response: `hits` plus `diagnostics` (`route`, `coverage`, `warnings`). Check `coverage` before treating zero hits as absent.

### Claude Code (MCP)

```sh
claude mcp add --transport http gitfar https://gitfar.example.com/mcp \
  --header "Authorization: Bearer gfr_…"
```

When `[search].repos` is configured, the endpoint also lists the `search_code` tool.

## Building from source

Requires a stable Rust toolchain, a C compiler and cmake (TLS uses aws-lc-rs). The server needs git ≥ 2.33 at runtime.

```sh
cargo build --release -p gitfard -p gitfar   # binaries in target/release/
cargo test
```

| Crate | Role |
| --- | --- |
| [`crates/gitfard`](crates/gitfard) | Server: cache, authorization, primitive execution, HTTP API and MCP |
| [`crates/gitfar`](crates/gitfar) | CLI client |
| [`crates/gitfar-proto`](crates/gitfar-proto) | Shared request/response types |

## Documentation

- [Deployment](docs/deploy.md) — image, configuration, TLS, tokens, monitoring
- [Cross-repository search evaluation](research/tantivy-search-evaluation.md) — repeatable two-repo and synthetic 1,000-repo benchmark, real-sample format and gaps
- [Design spec (v1)](docs/spec/v1.md)
- [Architecture decisions](docs/adr/)
- [Glossary](GLOSSARY.md)

## Non-goals (v1)

Remote writes, semantic/vector search, multi-tenant SaaS, multi-instance deployment, and issue/PR metadata search. See [spec §8](docs/spec/v1.md#8-v1-不做).

## License

[MIT](LICENSE)
