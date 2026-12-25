# Mistral NemoChonk-Nano-95B: first look

*One of the reviews of [December 2026](README.md), as the model wrote it. Left out: what it found about the recorded firmware. Its pictures are not in the repository.*

## What was good

- **Browser:** **Link to trace** aligns the current plot with the trace and recomputes charge/energy; clicking a trace region cross-highlights nearby board and power records. Regex filtering cleanly isolated the six p256-sign log lines.
- **Command line:** `summary`, targeted `search`, and `around` gave bounded, canonical `seq`/`src` evidence. `trace spans` made the slow operations immediately comparable, and `instrument stats` provided real offline range energy—not just one-second samples.
- **Skill:** the short evidence workflow and canonical citations were helpful; the trace command it points to also made gap warnings explicit.

## What was bad or confusing

- On the benchmark, the trace opens across **44.2 s**, but current initially shows only the **last 30 s**; I had to discover Link to trace to compare them.
- The trace Statistics popover is tiny, its span columns have no visible labels, and the list is clipped. A plain drag over current only produced a hover tooltip; I may have missed the intended range-selection gesture.
- Offline energy is under **`instrument stats`**, not an obvious `power`/`sessions` command, and requires an explicit range. My first `power` attempt and incorrect sequence ranges were my mistakes, but the discoverability and scope documentation could be better. The skill does not mention this power workflow.
- Wrapped firmware hex still dominates the small log viewport. I looked for exact per-algorithm energy and did not find it; I only obtained run→done window estimates.

**First change / verdict:** make one shared, explicit time-range selection drive trace, current, logs, and energy, showing units and whether settling is included. I **would use it for my own board** for correlation, but want clearer per-operation energy and gap handling before relying on it for battery decisions.
