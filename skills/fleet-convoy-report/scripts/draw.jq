# The critical path drawn: its graph (summary.jq's) as Graphviz DOT, and the --path page around the
# drawing. Each ticket in its stage's color, ⚓ anchored; an ally's ring dashed, 🤝 its owner; an open
# blocker outside the convoy dashed, with its convoy; the goal ringed in red.

def stages: [["done", "Done", "#184f95", "#fff"], ["qa", "In-QA", "#008300", "#fff"],
  ["progress", "In-Progress", "#fab219", "#0b0b0b"], ["todo", "To-Do", "#d9d8d3", "#0b0b0b", "#898781"]];
def stage($id): first(stages[] | select(.[0] == $id));
def short: if length > 42 then .[:41] + "…" else . end;
# A title in at most two lines of about 26 characters, broken between words, "…" when cut.
def wrapped: (reduce splits(" +") as $w ([""]; if (.[-1] | length) + ($w | length) > 26 and .[-1] != ""
    then . + [$w] else .[-1] = ([.[-1], $w] | map(select(. != "")) | join(" ")) end)) as $lines
  | $lines[:2] | map(@html) | join("<br/>") + (if ($lines | length) > 2 then "…" else "" end);
def link($url; $key): if $url == "" then null else $url | split("{key}") | join($key) end;

def dot($url):
  .goal as $goal
  | ["digraph path {",
     "  graph [rankdir=TB, bgcolor=\"transparent\", nodesep=0.3, ranksep=0.5];",
     "  node [shape=box, style=\"rounded,filled\", fontname=\"Helvetica\", fontsize=10, margin=\"0.15,0.08\"];",
     "  edge [color=\"#898781\", arrowsize=0.6];"]
  + [.nodes[] | .key as $k | link($url; $k) as $href
     | (if .outside then
          {label: "<b>\($k | @html)</b><br/>\(if .convoy then "convoy #\(.convoy)" else "in no convoy" end)",
           style: "rounded,dashed", color: "#898781", fontcolor: "#898781"}
        else stage(.stage) as [$id, $name, $fill, $ink, $ring]
          | {label: "<b>\($k | @html)\(if .held then " ⚓" else "" end)</b><br/>\(.title // "" | wrapped)\(
               if .ally then "<br/>🤝 \(.ally | short | @html)" else "" end)",
             fillcolor: $fill, fontcolor: $ink, color: ($ring // $fill)}
          + if $k == $goal then {color: "#d03b3b", penwidth: 3}
            elif .ally then {color: "#898781", penwidth: 2, style: "rounded,filled,dashed"} else {} end end)
     + (if $href then {URL: $href, target: "_blank"} else {} end)
     | "  \($k | tojson) [" + ([to_entries[] | if .key == "label" then "label=<\(.value)>" else "\(.key)=\(.value | tostring | tojson)" end] | join(", ")) + "];"]
  + [.edges[] | "  \(.from | tojson) -> \(.to | tojson)\(if .outside then " [style=dashed]" else "" end);"]
  + ["}"]
  | join("\n");

def page($svg):
  .critical as $cp | .convoy as $c | ($cp.forecast // null) as $f
  | def li: "<li>\(.)</li>";
  def swatch($style; $text): "<span><i style=\"\($style)\"></i>\($text)</span>";
  [ "<h1>\("\($c.title // $c.key) (\($c.key)) — critical path" | @html)</h1>",
    "<p class=\"sub\">\(.generated[0:10])</p>",
    "<div class=\"legend\">"
      + ([stages[] | swatch("background:\(.[2])\(if .[4] then ";border:1px solid \(.[4])" else "" end)"; .[1])]
         + [swatch("border:2px solid #d03b3b"; "Goal"), swatch("border:1px dashed #898781"; "Ally"), "<span>⚓ anchored</span>"]
         | join("")) + "</div>",
    if $cp == null then "<p class=\"note\">The convoy names no goal, so no critical path.</p>" else
    ( "<h2>Delivery forecast: \($f.date // "—")</h2>",
      "<ul>",
      ("\(stage("done")[1]): \($cp.counts.done)/\($cp.total) (\($cp.done_pct)%)" | @html | li),
      ("On the path: \($cp.total) tickets: \([stages[] | "\($cp.counts[.[0]]) \(.[1])"] | join(" · "))"
        + (if $cp.outside > 0 then "; \($cp.outside) open blockers outside the convoy" else "" end)
        + (if $f then ". Open: \($f.open)." else "." end) | @html | li),
      "</ul>",
      if $f == null then "<p class=\"note\">No forecast: the goal is done, or no ticket of the convoy merged in the last 14 days.</p>" else
      ( "<details><summary>How it's forecast</summary><ul>",
        ("Pace: \($f.merged) of the convoy's tickets merged in the last 14 days: \($f.pace) a day." | @html | li),
        ("Link: the median days from a ticket's dispatch to its merge, over the \($f.links) of them the fleet dispatched: \($f.link)." | @html | li),
        ("Depth: the longest chain of open tickets to the goal, \($f.chain | join(" → ")): \($f.depth)." | @html | li),
        ("Forecast: \(.generated[0:10]) + max(depth × link, open ÷ pace) = max(\($f.by_depth), \($f.by_pace)) = \($f.days) days." | @html | li),
        "</ul></details>" ) end,
      "<h2>Critical path (\($cp.total))</h2>",
      "<div class=\"card\">\($svg)</div>" ) end ]
  | join("\n");
