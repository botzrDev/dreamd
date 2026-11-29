# dreamd compared

Honest comparison of the current tree (dreamd column re-checked for 1.3.2; competitor cells and star counts are as dated in the table, 2026-07-14, and were not refreshed). Concede competitor strengths; name our gaps.
For the product story, see [marketing.md](./marketing.md). For install and usage, see the [README](../README.md).

---

## TL;DR

| Dimension | dreamd 1.3.2 | Mem0 | Letta Code | Anthropic MCP memory (ref) | Cline Memory Bank |
|---|---|---|---|---|---|
| Cross-harness portability | ✓ Claude Code / Cursor / Cline share one `.agent/` | ✓ MCP + broad framework integrations; hosted path common | — harness-native (stateful Letta agent) | ✓ any MCP-capable client | — Cline-native markdown ritual |
| Salience-aware recall | ✓ BM25 × published formula ([SPEC.md](../SPEC.md)); `dreamd recall --explain` / `dreamd blame` / `dreamd score --explain` | extraction + retrieval (managed / hosted options) | agent-managed memory / sleep-time reflection | string search over knowledge-graph nodes | LLM reads structured markdown; no ranking formula |
| Vector embeddings | — lexical only (BM25 × salience, including the `LESSONS.md` document layer; no vector or hybrid recall) | ✓ typically vector / hybrid in product surface | not claimed here | — (graph JSON, not embeddings) | — |
| Schema versioning | ✓ `schema_version: "1.0.0"` on episodic records | product-specific (verify in their docs) | MemFS / context-repo layout (evolving) | tool/schema of the reference server | informal markdown file set |
| File-system source of truth | ✓ JSONL + Markdown in-repo ([SPEC.md](../SPEC.md)) | often DB / service-backed; local options vary | ✓ git-backed MemFS / context repositories | local JSON knowledge graph file | ✓ markdown files in the project |
| LLM consolidation | ✓ opt-in LLM dream cycle with deterministic fallback when no key / over cap / `--no-llm` | extraction / update pipelines (typically LLM-assisted) | ✓ sleep-time / dreaming subagents | — no dream-cycle contract | manual / prompt-driven “update memory bank” |
| Maturity / stars | small OSS — **4★** on `botzrDev/dreamd` (2026-07-14) | ~60.8k★ `mem0ai/mem0` (2026-07-14) | ~2.8k★ `letta-ai/letta-code` (2026-07-14) | ref lives in `modelcontextprotocol/servers` (~88.5k★ monorepo, 2026-07-14; not memory-only) | pattern inside Cline (~64.7k★ `cline/cline`, 2026-07-14); not a separate star counter |
| OS support | Linux, macOS, and Windows (learn, dream cycle, Tantivy index). Windows is loopback TCP; no prebuilt `dreamd-mcp` binary. Directory flush is not a power-loss proof | cross-platform / cloud clients | verify current CLI/platform matrix | Node/`npx` (broad host support) | wherever Cline runs |

Cell legend: ✓ = strength for that dimension; — = not offered (or not yet for dreamd); short prose = partial / different shape. Competitor cells lean cautious when unverified from this repo.

---

## Weaknesses we own

Pulled from [AGENTS.md](../AGENTS.md) scope — not a marketing softener:

- **No vector embeddings.** Recall is Tantivy BM25 × salience, including the `LESSONS.md` document layer. Embedding / hybrid recall is not shipped; the optional `vectors` build feature only downloads a model and does not rank ([vectors.md](./vectors.md)).
- **Windows runs learn, the dream cycle, and the Tantivy index** over loopback TCP. The directory flush follows the Unix call order and is not a power-loss proof. There is no prebuilt `dreamd-mcp` Windows binary. See [windows.md](./windows.md).
- **No auto dream cycle.** `dream_cycle_mode = "auto"` makes `dreamd watch` hard-error; cycles run when you invoke them (`dreamd dream` / `npx -y dreamd-mcp dream`, or `POST /api/v1/dream`). There is no MCP dream tool. See [configuration.md](./configuration.md).
- **`dreamd memory` is deprecated.** Every subcommand (`branch`, `checkout`, `branches`, `delete`, `diff`, `bisect`) still runs and is removed in 2.0. Branch the `.agent/` files with git. See [branching-guide.md](./branching-guide.md).
- **A signature shows who wrote a record, not that it is true.** The ledger records which event fed which index document and lesson, and `dreamd doctor --provenance` re-checks it. From 1.4.5, stored ledger roots and the forget receipt are signed with a per-user key, but the key holder can rewrite and sign again, `source_harness` is caller-asserted, and `dreamd forget --proof` writes a receipt, not a cryptographic proof. See [provenance.md](./provenance.md).

Maturity is also a gap: dreamd is a small open-source project (star count date-stamped in the table). On dense-vector recall benchmarks today, we lose — that is intentional substrate work, not a denied shortfall. See [marketing.md](./marketing.md) on natural language vs embeddings.

---

## Per-competitor notes

### Mem0

**What they own:** A mature memory product with extraction-based pipelines, MCP and framework integrations, and a managed / hosted path when you want memory without operating a local daemon.

**What dreamd offers instead:** Local-first by default — no API key required — with memory as plain JSONL and Markdown under `.agent/` that you can `git diff` and hand-edit. If you want managed memory, use Mem0. If you want memory you own in the repo, use dreamd.

### Letta Code

**What they own:** A memory-first *coding agent harness*: long-lived agents, MemFS / context repositories, sleep-time dreaming, and self-editing memory. That is a full agent product, not a sidecar.

**What dreamd offers instead:** A thin memory layer beside Claude Code, Cursor, or Cline — not a replacement runtime. dreamd does not ask you to switch harnesses; it gives those harnesses a shared `.agent/` store via MCP.

### Anthropic MCP reference memory server

**What they own:** The canonical MCP memory *reference*: knowledge-graph tools (`search_nodes`, entity/relation CRUD), local JSON graph, drop-in `npx` packaging. Ideal when you want graph-shaped memory and the reference tool surface.

**What dreamd offers instead:** Episodic learnings with a published salience formula and a dream-cycle contract ([SPEC.md](../SPEC.md)). Tool names stay intentionally familiar (`search_nodes` / `append_node` — see [AGENTS.md](../AGENTS.md) / [ARCHITECTURE.md](../ARCHITECTURE.md)) so an MCP client can swap servers with a config edit, while the on-disk shape remains `.agent/` rather than a knowledge graph.

### Cline Memory Bank

**What they own:** A proven, harness-native documentation ritual — structured markdown files plus custom instructions so Cline reloads project context after every session reset. Zero daemon, human-editable, and deeply integrated with how Cline users already work.

**What dreamd offers instead:** The same “memory in the repo” instinct, but as a shared protocol across harnesses: scored recall, append-only episodic log, and adapters for Claude Code / Cursor / Cline ([adapters/](../adapters/)). Use Memory Bank when you stay inside Cline and want a docs workflow; use dreamd when the lesson must travel with you to the next IDE.

---

## When challenged (pointers)

For claims that draw HN heat, prefer live evidence over paste-walls (no separate rebuttal pack):

| Challenge | Evidence |
|---|---|
| “Salience is marketing fog” | Formula and contract in [SPEC.md](../SPEC.md); query-time computation in [ARCHITECTURE.md](../ARCHITECTURE.md); walkthrough in [GUIDE.md](../GUIDE.md) |
| “Just use embeddings” | Substrate bet in [marketing.md](./marketing.md) (“Why natural language, not embeddings”) and [ARCHITECTURE.md](../ARCHITECTURE.md) |
| “Unsafe local daemon” | Threat model and socket UID checks in [SECURITY.md](../SECURITY.md) |
| “How is this different from Mem0 / a graph memory?” | This page + [marketing.md](./marketing.md) positioning table |
| “Show me inspectability” | `dreamd recall --explain` / `dreamd blame` in [GUIDE.md](../GUIDE.md) §8; `explain=1` citations in [observability.md](./observability.md); plain JSONL under `.agent/` |
