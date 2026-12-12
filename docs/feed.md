# Feeding another program

```sh
timeless-acct feed                          # now, every two seconds
timeless-acct feed --view units --rows 20
```

`feed` is [`watch`](watching.md) for a program that draws it some other
way: a panel on a desktop, a page. It writes a line of JSON for each
reading, and takes a line of JSON on its standard input for what to look
at. It ends when its standard input is closed, so it does not outlive the
program that started it; from a shell, `< /dev/null` gives one reading.

Now is read from the kernel, and needs neither a collector nor a store.
Every other moment is read from the store. While now is looked at there is
a reading every `--refresh` seconds. A moment in the past is sent once, and
again when the store has been written to or the collector has started or
stopped.

## What to ask for

Any of these, together or one at a time:

| field | |
|---|---|
| `at` | a moment, as `--at` takes it, or epoch seconds; `null` or `"now"` for now |
| `shift` | so many seconds forward, or back |
| `step` | so many samples forward, or back |
| `tab` | `units`, `processes`, `jobs`, `exits` |
| `sort` | `cpu`, `memory`, `io`, `name`; units and processes only |
| `filter` | show only what matches; `""` for all |
| `unit` | show only this unit's processes, and go to them; `null` for all |
| `sums` | whether slices are among the units |
| `rows` | how many rows to send, up to 500 |
| `window` | how many seconds the timeline shows: ten minutes, an hour, six, a day, a week |
| `tree` | a job's `trace`: send its tree |
| `seq` | a number, sent back with every reading from then on |

Lines that are waiting are taken together, and answered with one reading:
a timeline can be dragged along without each moment passed being read.
`seq` says which answer is to which question.

## What is sent

`type` is `reading`, `tree`, or `refused`, and `v` the version of what is
written, which is 1. Fields may be added without it changing.

A `reading` has `live`, `at`, the `system`, the `rows` of the `tab`, and how
many there are in all (`total`). `empty` says that nothing was recorded at
that moment. `complete` is false if a search was cut short before it had
read all of the stretch. A figure that is not known is `null`. Times are
epoch seconds, sizes are bytes, rates are bytes a second, and CPU is percent
of one CPU (for the system, of all of them).

`store` says how far the store goes (`first`, `last`), whether a collector
is `recording` into it, and, if there is no store to read, why (`missing`).

`timeline` is there only when it is another than the one last sent:
`points` are `[time, percent]`, and `incidents` `[time, fault]`, for each
process that ended badly; `fault` is false for one that was killed.

Command lines are in the rows of exits and jobs, and may have secrets in
them: see [Secrets](recorded.md#secrets).
