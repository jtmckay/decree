---
name: deploy
machine:
  description: Build, ask a person, ship, check what is live, and go back if it does not work.
  initial: build
  states:
    build:
      invoke: build
      transitions: { done: approval }
    approval:
      invoke:
        reply:
          question: Ship this build?
          notify: notify_person
      transitions:
        approve: { target: ship, description: Make it live. }
        reject: { target: rejected, description: Leave what is live as it is. }
    ship:
      invoke: ship
      transitions: { done: smoke_test, error: roll_back }
    smoke_test:
      invoke: smoke_test
      transitions: { done: done, error: roll_back }
    roll_back:
      invoke: roll_back
      transitions: { done: rolled_back }
    done: { final: true }
    rejected: { final: true }
    rolled_back: { final: true }
    failed: { final: true }
scripts:
  build.sh: |
    #!/usr/bin/env bash
    # Build the release into the run's folder, so what a person approves is what ships,
    # whatever changes meanwhile. This one copies site/; put your build command here.
    set -euo pipefail
    mkdir -p "${DECREE_RUN_DIR}/release"
    cp -R site/. "${DECREE_RUN_DIR}/release/"
    echo "built $(find "${DECREE_RUN_DIR}/release" -type f | wc -l | tr -d ' ') file(s)"
  notify_person.sh: |
    #!/usr/bin/env bash
    # Tell someone a build waits. This one prints; yours may post to a chat.
    echo "${DECREE_QUESTION} Reply with: decree reply ${DECREE_WAIT_ID} approve"
  ship.sh: |
    #!/usr/bin/env bash
    # Copy the release to $DEPLOY_TO/releases/<run id>/, note what was live, and point
    # $DEPLOY_TO/current at the new one.
    set -euo pipefail
    to=${DEPLOY_TO:?set it in .decree/.env: the folder to deploy to}
    release="releases/${DECREE_MESSAGE_ID}"
    mkdir -p "${to}/${release}"
    cp -R "${DECREE_RUN_DIR}/release/." "${to}/${release}/"
    live=$(readlink "${to}/current" || true)
    [ "${live}" = "${release}" ] || echo "${live}" > "${DECREE_RUN_DIR}/previous"
    ln -sfn "${release}" "${to}/current"
    echo "live: ${release}"
  smoke_test.sh: |
    #!/usr/bin/env bash
    # Does what is live work? Here, the front page is not empty; for a server, ask it with
    # `curl --fail`.
    set -euo pipefail
    [ -s "${DEPLOY_TO}/current/index.html" ] || { echo "index.html is missing or empty" >&2; exit 1; }
    echo "index.html is there"
  roll_back.sh: |
    #!/usr/bin/env bash
    # Make what was live before this run live again. Without `previous`, ship changed nothing.
    set -euo pipefail
    [ -f "${DECREE_RUN_DIR}/previous" ] || { echo "nothing was changed"; exit 0; }
    previous=$(cat "${DECREE_RUN_DIR}/previous")
    if [ -n "${previous}" ]; then
      ln -sfn "${previous}" "${DEPLOY_TO}/current"
      echo "live again: ${previous}"
    else
      unlink "${DEPLOY_TO:?}/current"
      echo "nothing was live before"
    fi
---
# deploy

Builds `site/`, waits for a person's approval, puts the release in `DEPLOY_TO` (set it in `.decree/.env`) and points `current` at it. If the smoke test then fails, `current` goes back to the release before.
