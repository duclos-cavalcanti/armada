---
description: Answer the open review threads on the ticket's MR — treat each finding as false until you prove it against the code, docs and CI, then fix it your way (its remedy checked against every case), propose it when no AC of the ticket needs it, send a fix that's a ticket edit to that ticket, or push back with the evidence; escalate a finding that keeps coming back, and a ratified design re-opened once for the design; defer nits to one follow-up ticket; reply, resolve — through `fleetc review` / `fleetc reply` (forge-neutral). Count-gated, and surfaces floating review notes before declaring the MR clean.
argument-hint:
---

# Skill: fleet-parley

You are answering the reviewers on the ticket's MR. A review is a **claim, not a fact**: for
each open thread, **prove the finding before you act on it**, then derive and apply the fix
yourself, or push back with the evidence that it's wrong. Reply on the thread and resolve it:
once you've answered, it's the reviewer's to re-open. The reviewer diagnoses; you verify, and
own the correction.

**Ends with** every addressable thread handled (exit 0, `OPEN=N REVIEW_NOTES=M` on
stdout), or an escalation when a finding needs the operator (exit 1).

## Step 0 — Read the review and gate

```bash
set -euo pipefail
PACKET=$(fleetc packet)
[ -n "$(printf '%s' "$PACKET" | jq -r '.ship.iid // empty')" ] || { echo "no open MR" >&2; exit 1; }
# An MR approved once raises the bar, even after a push reset its approvals.
APPROVED=$(printf '%s' "$PACKET" | jq '.approved_at != null')
echo "APPROVED=$APPROVED"
REVIEW=$(fleetc review)   # your MR's: {open_threads, threads: [{id, path, line, author, body, resolved, tail}], floating_notes}
OPEN=$(printf '%s' "$REVIEW" | jq '.open_threads')
THREADS=$(printf '%s' "$REVIEW" | jq '.threads | length')
REVIEW_NOTES=$(printf '%s' "$REVIEW" | jq '.floating_notes | length')
if [ "$THREADS" -eq 0 ]; then
  echo "OPEN=0 REVIEW_NOTES=$REVIEW_NOTES"
  printf '%s' "$REVIEW" | jq -r '.floating_notes[] | "  floating-note [\(.created_at)] \(.author): \(.body[0:240])"'
  exit 0
fi
printf '%s' "$REVIEW" | jq -r '.threads[] | "== \(.id)\(if .resolved then "  (resolved, replied since)" else "" end)  \(.path // "-"):\(.line // "-")  @\(.author)\n\(.body)\n\(.tail | map("  -- @\(.author) [\(.created_at)]: \(.body)") | join("\n"))\n"'
```

`threads` holds every thread that may wait on you: each open one, and each resolved one a reviewer
replied in since the last sweep began (`resolved`). Its `tail` is what you haven't answered: the
notes after your last one in it. Most replies in a resolved thread close it ("discharged",
"verified fixed"): leave those unanswered, and the next sweep won't list them. One that asks for a
change is a finding like an open thread's: answer the tail, not the opening note, and resolve it
again once it's handled.

**Floating notes** are review comments that aren't threads (a reviewer's summary or HOLD).
They don't block the merge, so they aren't in `OPEN`, but they can gate an approval:
read them, and never treat `OPEN=0` as "review complete" while one asks for changes.

The scope authority is the **ticket** (`fleetc ticket`): its acceptance
criteria and its *Out of scope*.

## Step 1 — Prove each finding: false until proven

Treat every finding as **false until you prove it** against the ground truth:

- **the code** — at your HEAD and on `origin/HEAD`: read it, grep it, trace the path it names;
- **the docs** — the project's design records, doctrine and specs on `origin/HEAD`;
- **the ticket** (`fleetc ticket`) — its acceptance criteria and its *Out of scope*;
- **a run** — a command you execute (a grep, a build), or the pipeline's test run on your head
  (`fleetc ci`). Never run the tests yourself: the pipeline does.

Keep the evidence either way: `file:line`, the doc §, the command and what it printed.

- **Proven** → classify it below.
- **Disproven, or not proven** → **push back**: reply with what the code, the docs or the run
  actually show, and resolve. Never apply a finding you couldn't prove; never push back
  without evidence.

Then classify each proven finding — the first that fires wins:

1. **Its fix is in the tracker** — it asks nothing of this MR, only a ticket edit: another
   ticket's acceptance criteria, edge, tier, owner or description, or this ticket's description
   outside its ACs. A finding about a ticket this MR deferred to is one. You don't edit another
   ticket: ask for the edit, every thread it answers named, the exact new text in the body (the
   AC lines as they should read, not a summary):
   `fleetc propose --amend <KEY> --threads <id>,<id> --body -`. One ask per ticket: a new one
   replaces your open ask on it, so put every edit that ticket needs in it. Its convoy's captain
   applies, refuses or refers it to the operator. Reply "Pending amendment #<N> on <KEY>: <the
   edit in a line>." and leave the thread open. New work is a new proposal (`/fleet-propose`).
2. **Escalate** — you can't answer it; the operator rules:
   - **Two reviewers conflict** on the same lines; both can't be satisfied.
   - **It would amend this ticket's acceptance criteria, a design decision, or an invariant**:
     that's the ticket author's call, not a patch.
   - **It re-opens a ratified design**: a new invariant, option or requirement in a design the
     team has ratified. Never patch it. Escalate once for the design: every such thread goes in
     one case, the one already open for it if there is one. Reply on each "A change to the
     ratified <doc>: with the operator in case #N, not patched here." and leave it open.
   - **It keeps coming back**: this MR already fixed the same lines or rule for it twice
     (`git log --oneline -L<from>,<to>:<path> "origin/$(printf '%s' "$PACKET" | jq -r .ship.target)..HEAD"`
     shows the rewrites). Stop patching: reply "<n>th failure of this rule; needs a design
     ruling, escalated", and leave it open.
3. **True, not this ticket** — ask whether one of *this* ticket's acceptance criteria needs it.
   If none does, it's a follow-up, however true: propose it (`/fleet-propose`), or add it to a
   follow-up this MR already proposed on the same subject. Reply "Proven, but outside <KEY>'s
   ACs (<the ACs you checked>). Proposed as <KEY-N>." and resolve. The exception: a proven
   correctness or security defect in what this MR itself adds is fixed here (Apply).
4. **Defer a nit** — always, approved MR or not: a nit is what the reviewer labels one (`nit`,
   `[nit]`), or a pure style / naming / polish ask that changes no behaviour, correctness, test,
   or doc accuracy. It goes to the MR's nits ticket (Step 3), never into this MR, even when it's
   a one-line fix.
5. **Apply** — the fix is yours, held to the same proof as the finding:
   - **Prove the remedy.** A reviewer's suggested fix or text is a second claim, and it can be
     wrong where the finding was right. Never paste it: write the fix from your own reading, and
     prove every statement your fix makes as you proved the finding. Check the remedy, the
     reviewer's or yours, against **every case** the rule or text covers, not just the one
     reported, and list the cases in the reply. **Right problem, wrong remedy**: "Right problem;
     your remedy fails <case> (<file:line>). Applied <X> instead."
   - **Fix the class.** A finding is one sighting of a mistake. Name the mistake (the wrong
     claim, assumption or shape), search your whole diff for it, and fix every instance now: the
     reply lists each site. Fix only the sighting, and the next round finds the rest one by one.
6. **Asks nothing** (a verdict, a pass, an acknowledgement): reply with the disposition
   (`--disposition already_satisfied`: nothing to change) and resolve it now.

**Your settled amendments first.** `fleetc amendments` lists your asks. For each one settled
since its threads were last answered: **applied** → quote the new lines from `fleetc ticket
<KEY>` on each of its threads, resolve them, and ask their reviewers to look again (Step 3);
**refused** → reply with its reason on each, and resolve; a thread that comes back on it is a
finding that keeps coming back: escalate it. An open or referred one: leave its threads open, as
they are.

A finding that leaves a choice open (two fixes both prove out) is yours to make when it's
reversible: changing this MR alone would undo it, and it sets no user-visible behaviour and no
pattern other tickets will copy. Make it, say so in the reply, and add a `Decision:` line to the
MR description. Otherwise escalate it (2).

**An approved MR** (`APPROVED=true`: fully approved once, even if a push has since reset it)
pushes back harder: a push resets its approvals and costs a review round. Apply only a proven
defect — wrong behaviour, a correctness or security bug, an acceptance criterion not met.
Anything short of that (readability, a refactor, a test beyond the ACs, doc polish) is deferred
to the nits ticket like a nit.

A proven finding is fixed now, except: one whose fix is in the tracker is sent to its ticket; a nit, or
a non-defect on an approved MR, is deferred; one no AC needs is proposed; one that keeps coming
back, or re-opens a ratified design, is escalated. An unproven one is pushed
back. Nothing is "ticketed for later" otherwise.

## Step 2 — Fix, verify, push

Only once every thread is settled (Step 1) and every fix is in the worktree: commit and push
**once**, never per thread; the pipeline runs the tests on it. After a rebase, push with
`--force-with-lease`, never plain `--force`.

## Step 3 — Reply and resolve

**Deferred nits first:** they all go to **one** ticket per MR, "Nits from !<iid>" (a task, one
bullet per thread: its file:line and ask). If it's already proposed (`fleetc proposal` lists
it), add this round's bullets to it — `fleetc ticket edit <KEY> --body -`, starting from
`fleetc ticket <KEY>`, since it replaces the description whole. Otherwise propose it with
`/fleet-propose`. Then reply on each deferred thread with `--disposition deferred --deferred-to
<KEY>` and "<a nit | not a defect, and the MR is approved>.", and resolve it.

Every reply that settles a thread says how, by **exactly one** disposition (the fleet's shared
reviewer-precision contract): fleetd writes its prefix (`fixed`, `rejected-with-reason:`,
`deferred-to-ticket: <KEY>`) on the reply and records it against the thread's opener.

| You… | `--disposition` |
|---|---|
| pushed a code, test or doc change for it | `fixed` (name the commit and how you verified it) |
| proved it already holds at HEAD, an earlier commit fixed it, or another thread duplicates it | `already_satisfied` |
| proved it wrong against the code, docs or CI | `refuted` (cite the file and line) |
| declined an uncodified preference no repo rule enforces (never correctness, security, data integrity, error handling or a test gap) | `declined` |
| sent it to a follow-up ticket: the nits' ticket, a proposal, or an amendment to another ticket | `deferred`, with `--deferred-to <KEY>` |
| can't settle it without a ruling: an escalation, or a pending amendment | `blocked` (leave it open, its one question in the reply) |

For each other thread you handled (a push-back cites its evidence):

```bash
fleetc reply --thread <id> --resolve --disposition <one of the above> --body - <<'EOF'
<what you changed and why, and every site of the class — or, for "right problem, wrong
remedy", the diagnosis you accepted and the fix you chose instead>
EOF
```

**Resolve every thread you answer**: a fix, a deferral, a push-back with its evidence. Answering
is your job; judging the answer is the reviewer's, and one who disagrees re-opens the thread.
An ask for evidence CI produces (a test that must pass, a job that must go green) is answered
by the fix and a reply naming that job: resolve it. The pipeline gates the merge on its own,
green or red, so an open thread would only be a second gate on your sweep and your arm. Leave
open only what you can't answer yet: an escalation, until the operator rules, and a pending
amendment, until it's settled.

**Then ask the reviewers you answered to look again:** once per author of a thread you replied to
this sweep, `fleetc rereview --user <author>`. fleetd re-requests the review only of one holding a
change request (GitLab's ↻ beside them), which pings them; their request lifts only when they
approve. For anyone else it does nothing.

## Step 4 — Re-read and report

Your push may have answered a floating note, or a new verdict may have landed, so re-read
against the new HEAD:

```bash
REVIEW=$(fleetc review)
echo "OPEN=$(printf '%s' "$REVIEW" | jq '.open_threads') THREADS=$(printf '%s' "$REVIEW" | jq '.threads | length') REVIEW_NOTES=$(printf '%s' "$REVIEW" | jq '.floating_notes | length')"
printf '%s' "$REVIEW" | jq -r '.floating_notes[] | "  floating-note [\(.created_at)] \(.author): \(.body[0:240])"'
```

| Outcome | Action | Exit |
|---|---|---|
| Every thread handled, fixes pushed | the `OPEN=N THREADS=T REVIEW_NOTES=M` line above | 0 |
| An escalation | report the thread, what it asks, and the ruling it needs, in your response | 1 |
| The push is refused | report the error in your response | 1 |

The caller (the sailor) reads `OPEN` (the merge-blocking threads) and `REVIEW_NOTES` (read
them before treating the MR as clean), and escalates on exit 1.
