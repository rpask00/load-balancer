# Load Balancer

An HTTP load balancer written in Rust, with a live terminal dashboard (TUI) for
managing backend workers and switching balancing strategies on the fly.

The balancer accepts HTTP requests, picks a backend worker according to the
active strategy, and reverse-proxies the request to it. Backends ("workers") are
real OS child processes that the balancer spawns, monitors, and tears down at
runtime. 

<img width="1697" height="789" alt="Peek 2026-06-19 15-29" src="https://github.com/user-attachments/assets/35f4c6fa-81ed-4c5c-aa5f-37feda980a52" />


## Features

- **Reverse-proxy HTTP load balancing** built on `hyper` / `hyper-util` and
  `tokio`.
- **Pluggable balancing strategies** behind a trait + registry:
  - `Round Robin` — cycle through running workers in order.
  - `Least Connections` — pick the worker with the fewest in-flight requests
    (approximated via the worker's `Arc` reference count).
  - `Least Load` — pick the worker with the lowest connections-per-thread ratio.
- **Runtime strategy switching** via a `POST /strategy` HTTP endpoint or from the
  TUI.
- **Automatic strategy selection** via a rule-based `DecisionEngine` that
  periodically re-evaluates and applies the best strategy.
- **Dynamic worker pool** — spawn and shut down backend workers at runtime, each
  as a managed child process, with an automatic port pool.
- **Health checks & pruning** — background loops detect dead workers and reclaim
  their ports.
- **Interactive TUI dashboard** (`ratatui` + `crossterm`) with mouse and keyboard
  support for adding/removing workers and changing the active mode.
- **Load-generator tool** (`playground`) for firing concurrent traffic at the
  balancer.

## Architecture

```
                 ┌─────────────────────────────────────────────┐
   HTTP client   │                Load Balancer                 │
  ───────────►   │  127.0.0.1:1337 (hyper http1 server)         │
                 │                                              │
                 │   handle() ── strategy.select_worker() ──┐   │
                 │                                          │   │
                 │   ┌──────────────┐   ┌────────────────┐ │   │
                 │   │ Strategy     │   │ DecisionEngine │ │   │
                 │   │ Registry     │   │ (rule-based)   │ │   │
                 │   └──────────────┘   └────────────────┘ │   │
                 │   background loops: health-check, prune, │   │
                 │   auto-strategy, TUI dashboard           │   │
                 └──────────────────────────────────────────┼──┘
                                                             │ reverse proxy
                          ┌──────────────┬───────────────┬──┘
                          ▼              ▼               ▼
                    ┌──────────┐   ┌──────────┐    ┌──────────┐
                    │ lb_worker│   │ lb_worker│    │ lb_worker│   (child processes)
                    │  :3000   │   │  :3001   │ …  │  :30NN   │   axum servers
                    └──────────┘   └──────────┘    └──────────┘
```

The balancer holds a single shared `Arc<RwLock<LoadBalancer>>` that the HTTP
server, the TUI thread, and the background loops all coordinate through.

### Crate layout

| Path | Responsibility |
| --- | --- |
| `src/main.rs` | Entry point. Parses node flags, boots the HTTP server, TUI (or headless mode), and background loops (health check, pruning, auto-strategy). |
| `src/server.rs` | `axum` router: `POST /strategy` admin endpoint and the reverse proxy fallback. |
| `src/raft/` | Raft with openraft: type config, bootstrap/join, in-memory log store, state machine applying `Command`s to the `LoadBalancer`, HTTP network, the `Proposer` (single write path with leader forwarding), and the internal `/raft/*` + `/cluster/*` server. |
| `src/config.rs` | `NodeConfig` (per-node CLI flags) and cluster-wide constants (worker port range). |
| `src/load_balancer/load_balancer.rs` | Core `LoadBalancer`: worker pool, port pool, request preparation, strategy management, lifecycle. |
| `src/load_balancer/worker.rs` | `Worker`: spawns/manages an `lb_worker` child process, proxies requests, tracks status. |
| `src/load_balancer/strategy/` | `LoadBalancingStrategy` trait, `LoadBalancingPolicy` enum, `StrategyRegistry`, and the three strategy implementations. |
| `src/load_balancer/decision_engine/` | `DecisionEngine` trait and rule-based engines (`Engine1`, `Engine2`) that auto-select a strategy. |
| `src/tui/` | Terminal dashboard: `App` state, components (main menu, add-worker popup, mode selector), and rendering. |
| `src/bin/lb_worker.rs` | The backend worker binary — a minimal `axum` server that echoes the request and simulates latency. |
| `src/bin/playground.rs` | A concurrent load generator that hammers the balancer with requests. |

### Binaries

This crate produces three binaries:

- **`load_balancer`** (default, `src/main.rs`) — the balancer + TUI.
- **`lb_worker`** (`src/bin/lb_worker.rs`) — a backend worker. The balancer
  launches these itself; you normally don't run it by hand.
- **`playground`** (`src/bin/playground.rs`) — a load-testing client.

## How it works

1. **Workers.** Every worker is an HTTP endpoint (`ip:port`) and is one of two
   kinds:
   - **Managed** — an `lb_worker` process owned by one balancer node. Only the
     owner starts it (the binary is looked up next to the running executable,
     or at `LB_WORKER_PATH`, and gets `--host`, `--port`, `--num-threads`) and
     stops it by writing `shutdown\n` to its stdin. `lb_worker` is a small
     `axum` server that echoes the method/path it received and sleeps for a
     random interval to simulate work.
   - **External** — an endpoint started by someone else. The balancer only
     routes to it and probes it over TCP; it is never started or stopped, and
     it stays registered when the balancer exits.

   A managed process that dies is removed automatically. An unreachable
   external worker is marked `NotResponding`, skipped by the strategies, and
   comes back once it is reachable again.
2. **Request handling.** An `axum` router (`src/server.rs`) handles
   `POST /strategy`; every other request goes to the `proxy` fallback, which
   asks the active strategy to `select_worker()` and forwards the request to
   the chosen worker's address (`Worker::forward`).
3. **Strategy selection.** Strategies implement `LoadBalancingStrategy` and are
   produced by a `StrategyRegistry` keyed on `LoadBalancingPolicy`. The "load"
   signals (connection counts) are approximated using each worker's `Arc`
   strong-reference count.
4. **Background loops.** A periodic health check (every ~5s), worker pruning +
   port reclamation (a tokio task, ~1s; the lock is not held while waiting for
   a worker process to exit), and the decision engine (every ~5s, on the Raft
   leader, while auto mode is on). Their changes are proposed through Raft
   like any other. A manual strategy choice turns auto mode off until you
   select "Auto" again.
5. **TUI.** The dashboard renders the worker table and lets you add/delete
   workers and change the active mode using the keyboard or mouse.

> **Note:** On startup the node spawns demo workers (25 by default) with random
> thread counts. Change the number with `--workers` (`--workers 0` for none).

## Prerequisites

- A stable Rust toolchain — install via [rustup](https://rustup.rs/).
- A Unix-like OS. Worker shutdown uses Unix-specific process handling, so this
  targets Linux/macOS.

## Build

Build everything first — the balancer launches the **already-compiled**
`lb_worker` binary from the same directory as its own executable (e.g.
`target/debug/`), so it must exist before you start the balancer. `cargo run`
only builds the selected binary, so run a full build first:

```bash
cargo build
```

## Run

Start the load balancer (this also opens the TUI dashboard):

```bash
cargo run --bin load_balancer
# or simply:
cargo run
```

The balancer listens on `http://127.0.0.1:1337` by default. Workers are assigned
ports starting at `3000`.

### Node options

| Flag | Default | Meaning |
| --- | --- | --- |
| `--node-id` | `1` | Unique id of this node; owner of the worker processes it starts |
| `--host` | `127.0.0.1` | Address the node listens on; its worker processes bind to it too. Must be a concrete IP (not `0.0.0.0`) |
| `--port` | `1337` | Port for client traffic and the admin API (must be outside the worker port range) |
| `--raft-port` | `21001` | Internal port: Raft RPCs between nodes and cluster administration (`/raft/*`, `/cluster/*`) |
| `--join` | — | Raft address of a cluster member to join; without it the node starts a new one-node cluster |
| `--workers` | `25` | Worker processes started at boot |
| `--headless` | off | No TUI; logs also go to stderr; stop with Ctrl+C or SIGTERM |
| `--log-file` | `tui.log` | Log file |

```bash
cargo run --bin load_balancer -- --headless --workers 5
```

### Running a Raft cluster

Nodes replicate their configuration (strategy, auto mode, worker registry)
with Raft ([openraft](https://github.com/databendlabs/openraft)). Every change
— from the TUI, `POST /strategy`, the decision engine, the startup workers,
pruning and shutdown — is proposed to Raft and takes effect only once it is
committed; a follower forwards it to the leader. Every node proxies client
traffic to all workers in the shared registry; a managed worker process is
started only by its owner node.

A node started without `--join` forms a one-node cluster (that's also the
plain single-node setup). Others join it with `--join <raft address of any
member>`. Workers get ports from `3000` on the node's host, so give nodes on
one machine different loopback addresses (Linux routes all of `127.0.0.0/8`
to `lo`):

```bash
cargo build
./target/debug/load_balancer --headless --node-id 1 --host 127.0.0.1 --log-file node1.log
./target/debug/load_balancer --headless --node-id 2 --host 127.0.0.2 --log-file node2.log --join 127.0.0.1:21001
./target/debug/load_balancer --headless --node-id 3 --host 127.0.0.3 --log-file node3.log --join 127.0.0.1:21001
```

Each node adds its own `--workers` once the cluster has a leader, so the
registry above ends up with 75 workers: 25 run by each node. Changes made on
any node apply everywhere:

```bash
curl -X POST http://127.0.0.3:1337/strategy -d '{"strategy": "Round Robin"}'   # forwarded to the leader
curl http://127.0.0.2:21001/cluster/metrics                                      # role, term, leader
```

A TUI on any node shows the cluster live (see [Cluster panel](#tui-controls)).

What happens to workers:

- a worker whose process dies is closed and removed by its owner node,
- a node shut down with Ctrl+C / SIGTERM closes and removes its own workers
  through the cluster, so the others stop routing to them (if the cluster
  can't commit within 10 s, e.g. without a quorum, the processes are just
  stopped),
- the decision engine runs on the leader only and proposes a change only when
  the policy would actually change,
- external workers are removed by the leader once drained.

| Endpoint (internal port) | Purpose |
| --- | --- |
| `POST /cluster/join` | Add a node as a voter (`{node_id, raft_addr, http_addr}`); used by `--join` |
| `POST /cluster/init` | Initialize a cluster from a list of `{node_id, raft_addr, http_addr}` (normally not needed) |
| `POST /cluster/add-learner` | Add a node as a learner |
| `POST /cluster/change-membership` | Set the voters, e.g. `[1, 2, 3]` |
| `GET /cluster/metrics` | Raft view of this node: role, term, leader, applied log, membership |
| `GET /cluster/state` | This node's copy of the replicated state |
| `POST /cluster/write` | Propose a raw `Command` (JSON). On a follower: `421` with the leader in the body |
| `POST /raft/*` | Raft RPCs between nodes (append, vote, pre-vote, snapshot, transfer-leader) |

> **Current limitations:**
> - The Raft log is kept in memory: a restarted node has to rejoin under a new
>   node id, and a cluster that loses all nodes starts from scratch.
> - Workers of a node that crashed (not shut down) stay in the registry; they
>   fail health checks and receive no traffic, but only that node would remove
>   them. Remove them with `/cluster/write` (`CloseWorker`, then `RemoveWorker`).
> - With a cluster of 2+ nodes, changes need a majority: while it's missing,
>   proposals fail after 5 s (the TUI waits for that time).

To use a worker binary from a different location, set `LB_WORKER_PATH`:

```bash
LB_WORKER_PATH=/path/to/lb_worker cargo run --bin load_balancer
```

### Send traffic

In another terminal:

```bash
curl http://127.0.0.1:1337/test
```

Or use the bundled load generator to send concurrent batches:

```bash
cargo run --bin playground -- --iterations 100 --batch-size 5
```

| Flag | Default | Meaning |
| --- | --- | --- |
| `--iterations`, `-i` | `100` | Number of batches to send |
| `--batch-size`, `-b` | `5` | Concurrent requests per batch |
| `--target`, `-t` | `http://127.0.0.1:1337` | Balancer node to send requests to |

### Change the strategy at runtime

Via HTTP:

```bash
curl -X POST http://127.0.0.1:1337/strategy \
  -H 'Content-Type: application/json' \
  -d '{"strategy": "Round Robin"}'
```

Accepted strategy names: `Round Robin`, `Least Connections`, `Least Load`,
and `Auto`.

By default the balancer starts in **auto mode**: the decision engine picks the
strategy every ~5s. Choosing a specific strategy turns auto mode off, so your
choice sticks; send `{"strategy": "Auto"}` to hand control back to the
decision engine. The TUI header shows `(auto)` while auto mode is on.

Or change it from the TUI (see below).

## Tests

```bash
cargo test                                   # unit tests
cargo test --test cluster -- --ignored       # 3-node cluster end to end (Linux, ~20 s)
```

The cluster test starts three real nodes on `127.0.0.11`–`127.0.0.13` (ports
`18080` / `28080`, so it doesn't collide with a node on the defaults) with one
worker each, and checks that the registries converge, any node proxies, a
change made on a follower applies everywhere, a new leader takes over after
the leader is killed, and a node shut down gracefully removes its worker.

## TUI controls

| Key / Action | Effect |
| --- | --- |
| `↑` / `k`, `↓` / `j` | Move selection in the worker table |
| `a` / `A` | Open the "add worker" popup |
| `d` / `D` / `x` / `X` | Delete the selected worker |
| `q` / `Esc` | Quit |
| Mouse click | Select a row, press a button, or open the options menu |

**Add-worker popup:** type a name, `Tab` to switch to the address field, then
either a port (e.g. `3100`, starts a local `lb_worker` process) or `ip:port`
(e.g. `127.0.0.1:8080`, registers an external endpoint). `Enter` submits, `Esc`
cancels. The table's *Type* column shows `local`, `external`, or `node N` for
processes run by another node.

**Cluster panel:** the header shows this node's Raft role and term (on the
leader also how many voters it can reach, e.g. `3/3 voters`; on a follower
the current leader). The *Cluster* panel lists every member with its role
(Leader / Voter / Learner) and HTTP and Raft addresses. On the leader it also
shows whether each member keeps up with the log: `up to date`,
`N entries behind`, or `unreachable` (no response for 2 s).

**Options / mode menu:** opens the strategy selector so you can switch between
Round Robin / Least Connections / Least Load, or back to Auto.

## Configuration

Per-node settings are command-line flags (see [Node options](#node-options)).
Cluster-wide constants live in `src/config.rs`; they drive port assignment in
the replicated state, so all nodes must be built with the same values:

| Constant | Default | Meaning |
| --- | --- | --- |
| `FIRST_WORKER_PORT` | `3000` | First port assigned to spawned workers |
| `MAX_WORKERS_COUNT` | `1000` | Size of the worker port range |

Logs are written to `tui.log` in the working directory by default (the TUI
takes over the terminal, so logging goes to a file); see `--log-file`.

Admin API errors are reported with proper status codes: `400` for an invalid
strategy request, `503` when no worker is available, `502` when the chosen
worker fails.

## Extending

- **Add a balancing strategy:** create a type implementing
  `LoadBalancingStrategy` in `src/load_balancer/strategy/`, add a variant to
  `LoadBalancingPolicy`, and register it in `StrategyRegistry::default()`.
- **Add a decision engine:** implement the `DecisionEngine` trait (see
  `engine1.rs` / `engine2.rs`) with your own rules and wire it into the
  auto-strategy loop in `src/main.rs`.

## Tech stack

`tokio` · `hyper` / `hyper-util` · `axum` · `tower` · `ratatui` · `crossterm` ·
`clap` · `strum` · `serde` / `serde_json` · `color-eyre` · `reqwest` ·
`log` / `simplelog`
