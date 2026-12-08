# AgentOS

A userspace **Micro-OS for AI Agents** written in Rust.

## Architecture

- **`agentos-core`**: Core types (`AgentId`, `AgentState`, `CapabilitySet`, `ResourceBudget`, `IpcMessage`, `KernelError`).
- **`agentos-ipc`**: Async IPC & message bus supporting point-to-point agent mailboxes and topic pub/sub.
- **`agentos-vfs`**: Scoped Virtual Filesystem (`ScopedVfs`) with path-traversal protection and a persistent/in-memory KV `MemoryStore`.
- **`agentos-sandbox`**: Capability-based tool sandbox (`fs_read`, `fs_write`, `fs_list`, `shell`, `http_get`).
- **`agentos-llm`**: Provider-agnostic LLM gateway with rate limiting, concurrency control, `MockLlmProvider`, and `OpenAiCompatibleProvider`.
- **`agentos-kernel`**: Async micro-kernel scheduler with lifecycle control (`spawn`, `pause`, `resume`, `kill`, `wait`) and token/tool/wall-time budget enforcement.
- **`agentos-cli`**: Single-prompt runner, multi-agent demo, and built-in tool catalog.

## Quick Start

```bash
# Run a prompt offline, inspect the reply on stdout, and save it under .agentos_runtime
cargo run -p agentos-cli -- run "Summarize the purpose of an agent mailbox."

# Print a JSON result for scripts and choose where the agent writes its reply
cargo run -p agentos-cli -- run --json --root ./my-run "Hello AgentOS"

# Run the planner and worker demo offline
OPENAI_API_KEY= cargo run -p agentos-cli -- demo

# List built-in sandboxed tools
cargo run -p agentos-cli -- tools

# Run the workspace tests
cargo test --workspace --locked
```

## Running a prompt

`run` starts one agent with access to the LLM gateway and a file-write capability for its reply. By default the mock provider echoes the prompt, even when an API key is present. To generate a model response, set `OPENAI_API_KEY` in the environment and select the live provider explicitly. Set `OPENAI_BASE_URL` to the API root of a compatible server if needed. The provider appends `/chat/completions` to that root.

```bash
cargo run -p agentos-cli -- run --provider openai --model gpt-4o-mini \
  --timeout-ms 30000 --token-budget 2048 "Explain how pub/sub differs from a mailbox."
```

On success, stdout contains the reply and stderr reports its path under `<root>/agents/<uuid>/response.txt`. With `--json`, stdout contains a single object with `agent_id`, `response`, `artifact`, and `usage`. Provider errors and exceeded budgets return a nonzero exit status. The wall-clock limit covers the whole agent run. The token budget is passed to the provider as a completion limit and checked against reported prompt plus completion usage when the response arrives.

## Process lifecycle

`Kernel::spawn` registers a mailbox and returns the agent ID. `pause` takes effect when the agent reaches a cooperative checkpoint. `resume` releases a paused agent. `kill` moves an active agent to `Stopping` and cancels its async execution at the next scheduler opportunity. Multiple callers can `wait` on the same ID, including after it exits. The terminal state becomes visible after the kernel unregisters the mailbox and records final resource usage. A panic in the agent's run future becomes `Failed`.

The demo starts a planner and a worker, exchanges a task and reply over IPC, and prints their final states and usage. It uses the live provider when `OPENAI_API_KEY` is set to a nonempty value. The worker's summary is stored under its own VFS directory and in the shared namespace of `<root>/memory.json`.
