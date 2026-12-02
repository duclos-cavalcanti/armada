# The report's data: `fleetc context --convoy` (each ticket's derived facts) joined with the
# ledger's (ledger.sql), staged, flagged and graded. Inputs: $ctx, $led, $spend (the convoy's USD by
# role, from /fleet-cost-report's cost.sql), $url (the tracker's link with `{key}` for the ticket's
# key; "" for none), $now, $project.

# A ticket's stage on the line; cancelled leaves the count.
def stage: {done: "done", in_qa: "qa", in_progress: "progress"}[.status // ""] // "todo";
# The grade's weights, in thirds: each stage crossed counts the same.
def weight: {todo: 0, progress: 1, qa: 2, done: 3}[.];
# How far a set of tickets has moved, in %.
def grade: if length == 0 then 0 else (map(.stage | weight) | add) * 100 / (3 * length) | round end;
def median: sort | if length == 0 then null elif length % 2 == 1 then .[length / 2 | floor]
  else (.[length / 2 - 1] + .[length / 2]) / 2 end;
# When the goal lands: the longest chain of open tickets to it, a link each at the median days from
# dispatch to merge, unless the open tickets at the convoy's pace (merged a day, over 14 days) take longer.
def forecast($goal; $open; $blockers; $merges; $now):
  def chain($k): [$k] + ([($blockers[$k] // [])[] | select(IN($open[])) | chain(.)] | max_by(length) // []);
  if ($goal | IN($open[]) | not) then null else
  (chain($goal) | reverse) as $chain
  | ($merges | map(.days | select(. != null))) as $links
  | ($links | median) as $link | ($merges | length / 14) as $pace
  | if $link == null then null else
    {depth: ($chain | length), link: ($link * 10 | round / 10), links: ($links | length), merged: ($merges | length),
     pace: ($pace * 10 | round / 10), open: ($open | length)}
    | .by_depth = (.depth * $link | ceil) | .by_pace = (.open / $pace | ceil)
    | ([.by_depth, .by_pace] | max) as $days
    | . + {chain: $chain, days: $days,
           date: ($now[0:10] + "T00:00:00Z" | fromdateiso8601 + $days * 86400 | strftime("%Y-%m-%d"))} end end;

# The critical path as a graph, for any renderer (draw.jq draws it): its nodes, each ticket of the
# path and each open blocker outside the convoy (with its convoy's number), and its edges, blocker →
# blocked, an edge a longer chain already implies left out.
def graph($goal; $tickets; $edges; $outside):
  (reduce $edges[] as [$a, $b] ({}; .[$a] += [$b])) as $next
  | def implied($a; $b): {seen: [], todo: [$next[$a][] | select(. != $b)]}
      | until(.todo == [] or IN(.seen[]; $b); .todo[0] as $x | .todo |= .[1:]
          | if IN(.seen[]; $x) then . else .seen += [$x] | .todo += ($next[$x] // []) end)
      | IN(.seen[]; $b);
  {goal: $goal,
   nodes: ([$tickets[] | {key, title, stage, held: (.held != null and .stage != "done"), ally}]
     + [$outside | group_by(.[0])[] | {key: .[0][0], convoy: .[0][2], outside: true}]),
   edges: ([$edges[] | select(implied(.[0]; .[1]) | not) | {from: .[0], to: .[1]}]
     + [$outside[] | {from: .[0], to: .[1], outside: true}])};

$ctx[0] as $ctx | $led[0] as $led | $spend[0] as $spend
| ($led.manual) as $manual
| ($ctx.tickets | map(select(.status != "cancelled"))) as $live
| ($live | map(
    .key as $k
    | {
        key: $k,
        title: ($led.titles[$k] // ""),
        stage: stage,
        status: (.status // "unknown"),
        cog: .live_cog,
        mr: $led.mrs[$k],
        blocked_by: .waiting_on,
        blocked: ((.waiting_on | length) > 0 or .status == "blocked"),
        held: .held,
        manual: (.hand or .live_cog == "hand" or any($manual[]; . == $k)),
        escalated: .inspect,
        # A teammate's (assigned to them, or their MR open on it): never dispatched, still counted.
        ally: .ally,
        # On the critical path, as fleetd derives it: the convoy's goal and every ticket it waits on.
        critical: (.critical // false)
      })) as $tickets
| ($tickets | length) as $n
| {
    project: $project,
    generated: $now,
    ticket_url: (if $url == "" then null else $url end),
    convoy: ($led.convoy + {key: $ctx.convoy, plan: $ctx.plan}),
    total: $n,
    cancelled: ($ctx.tickets | map(select(.status == "cancelled")) | length),
    grade: ($tickets | grade),
    counts: {
      done: ($tickets | map(select(.stage == "done")) | length),
      qa: ($tickets | map(select(.stage == "qa")) | length),
      progress: ($tickets | map(select(.stage == "progress")) | length),
      todo: ($tickets | map(select(.stage == "todo")) | length),
      blocked: ($tickets | map(select(.blocked and .stage != "done")) | length),
      anchored: ($tickets | map(select(.held != null and .stage != "done")) | length),
      manual: ($tickets | map(select(.manual)) | length),
      escalated: ($tickets | map(select(.escalated)) | length),
      proposed: ($led.proposals | length)
    },
    critical: (if $ctx.goal == null then null else $ctx.goal as $goal | ($tickets | map(select(.critical))) as $cp
    | ($cp | map(.key)) as $path | ($tickets | map(.key)) as $keys
    # Each edge among the path's tickets, and each open blocker outside the convoy (with its own
    # convoy's number, null for none).
    | [$cp[] | .key as $t | ($led.blockers[$t] // [])[] | select(IN($path[])) | [., $t]] as $edges
    | [$cp[] | .key as $t | .blocked_by[] | select(IN($keys[]) | not) | [., $t, $led.convoy_nos[.]]] as $outside
    | {
      goal: $goal,
      outside: ($outside | length),
      graph: graph($goal; $cp; $edges; $outside),
      forecast: forecast($goal; [($cp[] | select(.stage != "done") | .key), ($cp[] | .blocked_by[] | select(IN($keys[]) | not))] | unique; $led.blockers; $led.merges; $now),
      total: ($cp | length),
      done_pct: (if $cp == [] then 0 else ($cp | map(select(.stage == "done")) | length) * 100 / ($cp | length) | round end),
      grade: ($cp | grade),
      counts: ($cp | reduce .[].stage as $s ({done: 0, qa: 0, progress: 0, todo: 0}; .[$s] += 1))
    } end),
    escalations: $led.escalations,
    spend: {usd: ($spend | map(.usd) | add // 0), by_role: ($spend | sort_by(-.usd))},
    tickets: $tickets,
    proposals: $led.proposals
  }
