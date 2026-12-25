# kimi-k3.2-flash: first look

*One of the reviews of [December 2026](README.md), as the model wrote it. Left out: what it found about the recorded firmware. Its pictures are not in the repository.*

## What is good
- **Browser trace–power linking works.** *Link to trace* aligned axes and rescaled away startup spikes; Shift-drag reports average/min/max, charge and energy. *Statistics → Spans in view* shows CPU %, p50/p99/max spans and explicit gap warnings (`screenshots/session-spans-view.png`).
- **CLI evidence discipline is strong.** Bounded `summary`, narrow `search`, `read --source` and `around --sequence` with `seq=` citations avoid log dumps. `trace summary` flags gaps, `trace blocked` shows competing threads, and `trace link` exposes uncertainty. The skill's concise rules work well once followed.

## What is bad / confused me
- **Current view starts poorly.** Unlinked by default, 213–298 mA inrush spikes flatten 15–19 mA activity onto 0 A (`screenshots/start.png`). Switching to `trace@2` leaves power unlinked. Recordings still show **Live**, **Following** and **WS: connected**.
- **No per-span energy and no CLI power analysis.** Clicking a span row zooms/moves a cursor (`Shown` became 3.66 s for a 921 ms span) rather than computing span energy; Shift-drag is manual. CLI has no power stats/energy command (`schema` mentions power 0 times); `read --source power` only returns 1 s lines.
- **Provenance and timing gaps are invisible in the UI.** In the 11-minute session, *Current (PPK2)* never says another board was measured; voltage controls include 5000 mV while the DUT ran at 3.3 V, tiny selections round to `Energy 0 Wh`, and the browser hides the 238 ms link uncertainty and host-vs-device clock skew (`screenshots/demo-initial.png`).
- **Papercuts.** CLI outputs literal `\r`; session ID is positional in `read`/`summary`/`trace` but `--session` in `search`, and `--dir` fails before the subcommand (my first `embed-log --dir ... sessions summary --session ...` failed — partly my syntax, partly inconsistency). Filtering `MSG: ` still shows `74 lines` and invalid regex `[` silently keeps old results (`screenshots/update-log-filter.png`). Header shows job name (`psa-matrix`), not session ID; `/` is a bare link list (`screenshots/root.png`). The skill omits `trace link`/`diff`/`check`.

## One change first / would I use it?
Add **average mA and energy columns to *Spans in view*** from linked PPK2 data, with link-uncertainty and power-source/voltage badges. That turns trace + power into an immediate answer. **Yes, I would use it** on my own board for cross-source debugging, after checking alignment and power provenance.
