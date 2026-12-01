# AgentOS

A userspace **Micro-OS for AI Agents** written in Rust.

## Architecture

- **`agentos-core`**: Core types (`AgentId`, `AgentState`, `CapabilitySet`, `ResourceBudget`, `IpcMessage`, `KernelError`).
- **`agentos-ipc`**: Async IPC & message bus supporting point-to-point agent mailboxes and topic pub/sub.
- **`agentos-vfs`**: Scoped Virtual Filesystem (`ScopedVfs`) with path-traversal protection and a persistent/in-memory KV `MemoryStore`.
- **`agentos-sandbox`**: Capability-based tool sandbox (`fs_read`, `fs_write`, `fs_list`, `shell`, `http_get`).
- **`agentos-llm`**: Provider-agnostic LLM gateway with rate limiting, concurrency control, `MockLlmProvider`, and `OpenAiCompatibleProvider`.
- **`agentos-kernel`**: Async micro-kernel scheduler with lifecycle control (`spawn`, `pause`, `resume`, `kill`, `wait`) and token/tool/wall-time budget enforcement.
- **`agentos-cli`**: CLI runner and multi-agent demo (`demo`, `tools`).

## Quick Start

```bash
# Run all workspace tests
cargo test

# Run the multi-agent demo (offline with MockLlmProvider)
cargo run -p agentos-cli -- demo

# List built-in sandboxed tools
cargo run -p agentos-cli -- tools
```
