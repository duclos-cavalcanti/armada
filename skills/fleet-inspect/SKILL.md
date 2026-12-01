---
description: Inspect a cog's escalation before it reaches the operator. Dispatches the lookout to weigh the escalated worker / hand / sailor's reason against its transcript, its worktree, its ticket and its convoy's plan, and to return a verdict in this skill's template — REFUTE (an option keeps the ticket's intent, fits the convoy's plan and clears the blocker: it's sent to the cog to unblock itself) or CONFIRM (no option passes all three: its captain rules it, when delegated, or recommends a ruling to the operator). For captains and the admiral.
argument-hint: <KEY-N> (a ticket whose cog is escalated)
---

# Skill: fleet-inspect

A cog escalated. Before the operator spends attention on it, have the **lookout** judge it in a
fresh context, as a subagent: is the escalation real, or does a way out keep the ticket's intent, fit the
convoy's plan and clear the blocker? Either way the
operator gets one structured summary — [`verdict.md`](verdict.md), in this skill's folder.

## Step 0 — Find the escalation

```bash
fleetc ledger "SELECT s.kind, r.state, r.last_action FROM sessions s JOIN reports r ON r.session_id = s.id
               WHERE s.ticket = '<KEY>' AND s.ended_at IS NULL"
```

Inspect only a live worker or sailor whose state is `escalated` (a captain finds them flagged
`inspect` in `fleetc context`). None → say so and stop.

## Step 1 — Dispatch the lookout

Dispatch the `lookout` subagent (the `Agent` tool) with only this:

> Inspect the escalation of the `<kind>` on `<KEY>`, by `<this skill's folder>/judge.md`. Answer
> in the template at `<this skill's folder>/verdict.md`.

Nothing else — not your read of it. It gathers the evidence itself, so its verdict is independent.

## Step 2 — Act on the verdict

Record it, whichever it is — the ledger keeps every verdict, and the dashboard shows it:

```bash
fleetc inspection <KEY> --verdict <confirm|refute> --body - <<'EOF'
<the verdict, as returned>
EOF
```

In a chat with the operator (the admiral), show them the verdict too. Then:

- **REFUTE** → when the way out names a step of the captain's (a blocker edge, an AC amendment
  that keeps behaviour and spirit), take it first, in your convoy: `fleetc ticket block <KEY> --by
  <KEY> --why "<the verdict's case>"`, or `fleetc ticket edit <KEY> --body - --why "<…>" --case <N>` (fleetd records the diff on
  the ticket). Then point the cog at the verdict you recorded, so it reads its way out there and
  unblocks itself. One line, never the verdict itself: the ledger holds it.
  ```bash
  fleetc send --cog <kind> --ticket <KEY> "Case #<N> was inspected: REFUTE. Read the verdict with fleetc inspection <KEY>, take its recommendation, and carry on."
  ```
- **CONFIRM** → send nothing yet. A captain settles it next (its *Settle the confirmed
  escalations*): it rules, in a delegated convoy, or records its recommendation for the operator
  (`fleetc recommend <KEY>`). A ruling goes on the case (`fleetc ruling <KEY>`), which sends it to
  the cog and keeps it for the convoy's next one. An admiral the operator convened shows them the
  verdict and rules with them.
