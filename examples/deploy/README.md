# Deploy: a person approves, and a bad release goes back

A deploy with one decision in it, made by a person, and no AI: build, ask, ship, test what is live, and roll back if the test fails.

```mermaid
stateDiagram-v2
    [*] --> build
    build --> approval: done
    build --> failed: error
    approval --> ship: approve
    approval --> rejected: reject
    ship --> smoke_test: done
    ship --> roll_back: error
    smoke_test --> done: done
    smoke_test --> roll_back: error
    roll_back --> rolled_back: done
    roll_back --> failed: error
```

The whole machine is one plugin file, [`deploy.md`](deploy.md). It deploys to a folder, so you can try it here: each release is a folder under `releases/`, and `current` is a link to the live one, the layout [Capistrano](https://capistranorb.com/documentation/getting-started/structure/) uses. To deploy to a server, put your own commands in its scripts; the machine stays the same.

## Running it

From a clone of decree, in a new project beside `examples/`:

```bash
mkdir -p my-site/site && cd my-site
echo "<h1>Hello</h1>" > site/index.html
decree init
decree install ../examples/deploy/deploy.md
echo "DEPLOY_TO=live" > .decree/.env
decree run deploy "The first release"
```

It builds, then asks you; answer `approve` and `live/current/index.html` is there.

A deploy is often queued by something that is no person at a terminal, such as a CI job, and approved later. This release is broken, and rolls itself back:

```bash
: > site/index.html
id=$(echo "An empty page" | decree emit --machine deploy)
decree daemon --once
decree reply "$id" approve -m "looks fine to me"
decree daemon --once
decree status "$id"
```

It ends in `rolled_back`, with `current` where it was. The run waits for its reply as long as it takes, through restarts, and the note is kept in its record.

## Changing it

- **What is built, shipped and tested:** `build.sh`, `ship.sh`, `smoke_test.sh` and `roll_back.sh` in `.decree/machines/deploy/scripts/`. Try them with `decree run deploy`, and keep them with `decree export deploy`.
- **Who is told:** `notify_person.sh`.
- **No answer in a day:** add `timeout: 24h` beside `notify:`, and `error: rejected` to the transitions of `approval`.
