# Telemetry from Claude Code

Claude Code can report every model request it makes, with real token counts and cost, using
OpenTelemetry. `dira` can receive that on your machine, compare it with what it already knows, and
pass it on to a collector you run.

It is off until you turn it on. None of it goes to the Dira cloud.

## Turn it on

```sh
dira otel on --print   # what would change
dira otel on
dira otel status       # is it arriving?
```

This changes your user settings (`~/.claude/settings.json`), never a repo's. Start a new Claude Code
session afterwards: open ones keep their old settings.

`dira otel off` puts the settings back, except for values you changed in the meantime.

**You already export to a collector?** It keeps getting data. dira forwards to it, in reduced form
unless you add `--original`. Your `OTEL_EXPORTER_OTLP_ENDPOINT` is not touched.

`dira otel on` refuses, and changes nothing, if:

| | What to do |
|---|---|
| your settings already have an `otelHeadersHelper` | Claude Code runs only one. Remove yours, or have your collector send to dira |
| your collector is reached over gRPC | run it with `--no-forward`, then add the collector's HTTP endpoint |
| Claude Code also exports traces over HTTP | turn `OTEL_TRACES_EXPORTER` off, or export traces over gRPC |
| your administrator's managed settings decide telemetry | ask them |

## What dira keeps

Token counts, cost, durations, status codes, model and built-in tool names, whether a tool call was
allowed and by what, and session, prompt and request ids.

Everything else is dropped before it is stored: prompts, answers, code, tool input, error text,
paths, MCP server names, and your email, account and organization. That holds even if you turned on
Claude Code's own content flags.

## Compare it with the transcripts

```sh
dira otel compare              # today
dira otel compare --week
dira otel compare --session <id>
```

This shows tokens and cost from both sources, and a reason for each difference: requests that failed,
requests Claude Code makes for itself, sessions without telemetry, or a price dira does not know.

## Forward it to your own collector

Any collector that takes OTLP over HTTP works.

```sh
dira otel target add local --endpoint http://localhost:4318

echo 'signoz-ingestion-key: <key>' | dira otel target add signoz \
  --endpoint https://ingest.eu.signoz.cloud --headers-stdin
```

- **Reduced data is the default.** It has Claude Code's own event and metric names, so dashboards built
  for them still find their data, with fewer attributes.
- **`--original`** sends exactly what Claude Code sent. That includes your email, and prompts and code if
  you turned those flags on. dira never writes it to disk, so what is waiting is lost on a restart.
- **`--signals logs,metrics,traces`** picks the signals. Traces need `--original`.
- **Header values** go to your keychain. The config holds only their names.
- If a collector is down, dira waits and tries again. Reduced data is kept for as long as your raw events
  are (`retention_days`). A collector that is down never holds up capture or another collector.

## dira's own metrics

Add `--dira-signals` to a target to also send, once a minute:

| Metric | Unit | |
|---|---|---|
| `dira.time.human` | s | your engaged time today, per project |
| `dira.time.agent` | s | agent time today, per project |
| `dira.time.meeting` | s | meeting time today, per project |
| `dira.leverage` | 1 | agent time per unit of your time |
| `dira.autonomy.agent_time_per_prompt` | s | agent time per prompt |
| `dira.autonomy.unasked_ratio` | 1 | share of tool calls that ran without asking you |

Projects are sent as a hash that only this device can produce. `--project-names` adds their names.
