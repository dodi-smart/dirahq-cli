# Anonymous usage analytics

dira counts which of its commands are used, how long they take and whether they fail. This tells
us what to improve and what breaks. It is on unless you turn it off, and it starts only after dira
has told you about it in your terminal.

It has nothing to do with the time and work dira tracks for you, and it says nothing about who you
are. Claude Code's telemetry is something else again: see [opentelemetry.md](opentelemetry.md).

## Turn it off

Any one of these is enough:

```sh
dira config set analytics.enabled off   # for good
export DIRA_TELEMETRY_ENABLED=0         # for this shell and what it starts
export DO_NOT_TRACK=1                   # the same, and other tools read it too
```

While it is off, nothing is counted, queued or sent. The next `dira` command also deletes whatever
was still waiting, together with the random id described below.

It is always off in CI, in headless runs, on cloud agent machines, and in builds of dira you
compiled yourself.

## What is sent

One request holds up to 100 events and these fields. There are no others, and a test compares this
table with the code.

| Field | What it is |
|---|---|
| `schemaVersion` | version of the format |
| `installId` | a random id, see below |
| `client.version` | version of dira |
| `client.os` | `macos`, `linux`, `windows` or `other` |
| `client.arch` | `aarch64`, `x86_64` or `other` |
| `events[].id` | a counter, so that an event sent twice counts once |
| `events[].day` | the day in UTC, never a time |
| `events[].event.name` | `command`, the only kind there is |
| `events[].event.command` | which command, from the list below |
| `events[].event.outcome` | `ok` or `failed` |
| `events[].event.durationMs` | how long it took, at most an hour |

The commands: `cloud_init`, `cloud_refresh`, `config`, `daemon`, `device_link`, `device_resync`,
`device_rotate_key`, `device_status`, `device_unlink`, `doctor`, `init`, `log`, `login`,
`loop_lint`, `meetings`, `nuke`, `onboard`, `otel`, `repo_add`, `report`, `sessions`, `skill`,
`start`, `status`, `stop`, `update`, `version`, `watch`, `zavet`.

Only a command you run in a terminal counts. Hooks, scripts and what your agents run do not.

## What is never sent

Arguments and options, error messages, file names, paths, code, prompts, repo names or anything
made from them, your name, email, account, workspace or device.

## The random id

`installId` lets us count installs. It is made from random numbers, not from your machine, your
device key or your account. It is never part of a request that is signed by your device or belongs to
your account, and these events travel on a connection of their own. When you turn analytics off it
is deleted. Turning them on again makes a new one.

## Where it goes

To the dira cloud your install is set to (`dira config get cloud_url`), whether or not this device is
linked. The cloud must not store the address it came from.

The daemon sends a few times a day. It keeps at most 500 events, for at most 7 days, and gives up on
events it could not send after three tries. No command ever waits for the network because of this.
