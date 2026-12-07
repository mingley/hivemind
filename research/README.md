# Research reports

Nine research threads, each run on 2026-11-10 against public primary sources:
repositories at pinned commits, official docs and specs, papers, and issue
trackers. Each report is saved verbatim as its research agent produced it. A
few were delivered in parts and joined here. Synthesis and decisions live in
[`docs/`](../docs/), and these reports are the evidence underneath.

Every substantive claim carries a label:

- **[V]** verified in a primary source;
- **[C]** a project, vendor, or author claim;
- **[I]** independent evidence;
- **[Inf]** the researcher's inference;
- **[?]** unknown.

Treat numbers as the sources' numbers: vendor benchmarks are leads, not proof.

| # | Report | Question | Headline finding |
|---|---|---|---|
| 01 | [Rust agent-memory systems](01-agent-memory-systems-rust.md) | Memorose, Aionforge, AndaDB/KIP, Statelet, HelixDB, memvid, funes, and others: what do they actually do? | None is ready to adopt. Aionforge and KIP have the best semantics; funes is the LLM-free episodic baseline to beat. All benchmarks are self-reported |
| 02 | [Storage and retrieval foundations](02-storage-and-retrieval-foundations.md) | Which embedded stores and indexes could we build on, and how durable are they? | Durability defaults are often weak. Exact vector search is feasible to about 1M per scope with quantization. No Jepsen evidence for any candidate |
| 03 | [Memory frameworks](03-memory-frameworks.md) | Graphiti/Zep, Mem0, Letta, and 20 others: semantics, write cost, evidence | Graphiti has the best temporal model at 8–19 LLM calls per episode. Mem0 v2 dropped updates. Independent studies show simple baselines match memory systems |
| 04 | [Coding-agent memory in practice](04-coding-agent-memory-practice.md) | How do Copilot, Claude Code, Codex, Cursor, Devin, and OSS tools do memory and coordination? | One shape everywhere: a tiny index plus details. Only Copilot checks citations. Stale files override code 90% of the time. 12 evaluation scenarios |
| 05 | [Literature and benchmarks](05-research-and-benchmarks.md) | What does research show, and how should we evaluate? | Annotated bibliography; benchmark matrix; baseline ladder; tiered reuse plan; a sketch of the missing shared-memory coding benchmark |
| 06 | [Architecture, distribution, protocols, security](06-architecture-distribution-protocols-security.md) | Concurrency, sync, consensus, MCP and gRPC, poisoning | Log as truth; one daemon per store; MCP 2026-07-28 is stateless; don't rely on push; poisoning is demonstrated in production |
| 07 | [Embeddings and local inference](07-embeddings-and-local-inference.md) | Which models and runtimes for a lean local service? | Lexical search always on; `bge-small` int8 as the default hybrid; model2vec as the pure-Rust fallback; version every embedding space |
| 08 | [Computational hippocampus](08-computational-hippocampus.md) | Which hippocampal theories yield testable engineering mechanisms? | Cards as keys, evidence as values; boundary episodes; salience as weight, not gate; gain × need consolidation; 9 rejected metaphors |
| 09 | [Engine design techniques](09-engine-design-techniques.md) | How to build our own all-Rust engine correctly | "Bitcask with segments"; one record per commit; fatal fsync errors; torn tail vs corruption; simulated-filesystem crash testing |

## Shared decisions and time-aware recall, December 3, 2026

- **[V]** LangGraph lets an agent retrieve a cross-session memory using a namespace and key. **[Inf]** In Hivemind, a team can use a scope and an exact `about` entity for this workflow. An atomic conditional create lets whichever agent arrives first establish the initial claim. [LangGraph memory storage](https://docs.langchain.com/oss/python/concepts/memory#memory-storage)
- **[V]** LongMemEval tests knowledge updates, temporal reasoning, and abstention, and reports retrieval gains from narrowing the time searched. **[Inf]** Hivemind can expose the assertion date and replacement history directly, giving the caller evidence for when a decision was recorded and which revision is current. [LongMemEval, ICLR 2025](https://proceedings.iclr.cc/paper_files/paper/2025/hash/d813d324dbf0598bbdc9c8e79740ed01-Abstract-Conference.html)

## Live coordination, December 7, 2026

- **[V]** Kubernetes lets a client read a collection and then watch changes starting from its resource version. **[Inf]** Hivemind can use a store ID and the exclusive log offset returned by recall to cover writes that happen between reading an agent's context and opening its watch. [Kubernetes API concepts](https://kubernetes.io/docs/reference/using-api/api-concepts/#efficient-detection-of-changes)
- **[V]** JetStream pull consumers track delivery and acknowledgement and can redeliver work. **[Inf]** Delivering a Hivemind update and completing a handoff are distinct events. Named checkpoints and explicit completion guarded by a work lease are a next step for restartable workers. [JetStream pull consumers](https://docs.nats.io/learn/jetstream/pull-consumers)
