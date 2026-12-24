---
id: DIRASH-0097
title: Product analytics are anonymous, told once before they start, and any one opt-out stops them
status: active
amends:
  - DIRASH-0079
  - DIRASH-0085
guards:
  - contract/src/analytics.rs
  - cli/core/src/analytics.rs
  - cli/core/src/store/analytics.rs
  - cli/dirad/src/analytics.rs
  - cli/dira/src/analytics.rs
  - docs/TELEMETRY.md
checks:
  - every opt-out turns them off and nothing overrides one :: cargo test -p dira-core --lib analytics::tests
  - an opt-out queues nothing and sends nothing :: cargo test -p dirad --lib an_opt_out_queues_nothing
  - in a real terminal, each opt-out counts nothing and empties the queue :: cargo test -p dira --test analytics_e2e
  - a request names nothing of the device :: cargo test -p dirad --lib an_analytics_request_names_nothing
  - three tries and then the events are dropped :: cargo test -p dirad --lib a_failing_cloud_gets_three_tries
  - the document lists exactly what is sent :: cargo test -p dira-core --test telemetry_doc
origin: recorded
verified: false
---

## Decision

dira counts which command a person ran in a terminal, whether it worked and how long it took. The
request is `AnalyticsRequest` in the contract, sent to `/api/device/v1/analytics`.

- **On by default, after a notice.** The first command in a terminal shows it once and is not
  counted itself. `dira onboard` shows it with the plan. Before that nothing is queued.
- **Any opt-out wins:** `analytics.enabled` in the config, `DIRA_TELEMETRY_ENABLED`,
  `DO_NOT_TRACK`, a CI job or another runner, and a build the release workflow did not make. The
  daemon then deletes the queue and the install id. An odd value counts as an opt-out.
- **Anonymous.** The install id is random and used for nothing else. The request is unsigned, goes
  out on an HTTP client of its own, and holds no device, account, generation or repo. It is the one
  request that does not go through `cloud::Gate`, which would tie it to the link. This amends
  DIRASH-0079.
- **It never costs a command anything.** `dira` hands the event to the daemon within 100 ms, after
  its own output. The daemon sends a few times a day.
- **Dropped, not retried for ever.** 500 events and 7 days at most, three tries on 429, 5xx or no
  answer, and none after any other refusal.

DIRASH-0085 called the queue opt-in. It is opt-out now, as issue #234 designed it.

## Why

Without it we cannot see which commands are used, how often they fail, or how many installs go on
to link.

The earlier design also sent a salted hash of the repo, its host, whether it is public, and an id
that the cloud joined to the device at link time. All of that is left out. A hash that is stable for
one install follows that repo through time, and asking a forge whether a repo is public sends its
name out. Joining the id to a device would end the anonymity for exactly the people who sign in.
`login` and `device_link` events that worked say how many installs link.

The environment opt-outs live in the person's shell, which the daemon does not see. So `dira`
decides for each command, and tells the daemon to forget what it holds.

## Rejected

- **Sending from `dira` itself.** A command would wait for the network.
- **Reusing the daemon's pooled client.** A signed request on the same connection would name the
  sender.
- **A time of day.** The day is enough, and a time could be matched with a sync.
- **An error kind.** Useful, and it would need a mapping that can never leak a message. It can be
  added later.

## Agent directives

- Never add a field that is free text, or made from a repo, path, person or device.
- A new field goes into the contract, `docs/TELEMETRY.md` and the contract test together.
- A new command goes into `counted` in `main.rs`. It is counted by name only.
- Never send this through `cloud::Gate`, `state.http` or with a signature.
- Never store or act on anything the answer says beyond "received".
