# decree_order

At daemon start, queue each machine's order/ files one at a time in file-name order, each as a top-level run of its own, once each, and again when a file changes.

Machine: [machines/decree_order/machine.yml](machine.yml)

```mermaid
stateDiagram-v2
    [*] --> settle
    adopt --> settle: done
    adopt --> failed: error (implicit)
    look --> pause: busy
    look --> failed: error (implicit)
    look --> record: passed
    look --> done: stopped
    next --> run: child
    next --> failed: error (implicit)
    next --> queue: found
    next --> done: none
    next --> look: queued
    pause --> settle: again (reply)
    pause --> settle: error
    pause --> settle: ready (reply)
    queue --> failed: error (implicit)
    queue --> done: full
    queue --> settle: queued
    record --> settle: done
    record --> failed: error (implicit)
    run --> adopt: done (machine: message next.md)
    run --> adopt: error
    settle --> pause: busy
    settle --> failed: error (implicit)
    settle --> next: idle
    settle --> done: other
    done --> [*]
    failed --> [*]
    note left of settle
        state_files: running, runs.txt
    end note
    note right of pause
        reply: wait
    end note
    note right of run
        machine: message next.md
    end note
```
