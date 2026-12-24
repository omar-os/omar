# Muse App: private connection and manual test evidence

The prototype lets a `MuseApp` task wait for an answer from the personal Muse App. OMAR serves pending tasks; Muse retrieves them with `GET /work` and returns output values with `POST /answer`. OMAR validates the task, output ports and values before continuing the workflow.

## Private HTTPS setup

Use a build containing PR #444. The released OMAR 0.5.0 build used in our separate development VM does not include this prototype.

1. Put the OMAR connector host and Muse's execution environment on the same Tailscale network. Muse must actually have private-network access; configuring a URL in its prompt alone does not provide that access.
2. Start the OMAR session and submit a workflow with a `MuseApp` agent. Keep the runtime and connector running while the task is pending.
3. On the connector host, serve its loopback port through Tailscale Serve:

   ```sh
   tailscale serve --bg http://127.0.0.1:8787
   tailscale serve status
   ```

   Use the private HTTPS URL printed by Serve. Configure tailnet access rules to allow the Muse device to reach that host on TCP 443. Use Serve, not Funnel, for this private setup. Do not open the connector's HTTP port to the public internet.

4. Start the connector with the same session and its advertised private HTTPS URL:

   ```sh
   omar -s muse muse-app --listen 127.0.0.1:8787 \
     --public-url https://YOUR-HOST.YOUR-TAILNET.ts.net
   ```

   `--public-url` only sets the URL in the setup instructions. It does not create a tunnel or make the URL public.

5. Give Muse that base URL and the connector's bearer token through its private credential setup. Each request needs `Authorization: Bearer <token>`. Keep the token out of Git, issue comments, screenshots and workflow outputs.
6. For a first test, explicitly ask Muse to perform one GET and one answer submission. Override the generated setup message's suggestion to save a skill and create a recurring task: neither is needed for a one-shot test. Keep TLS verification enabled.

When OMAR runs locally but Tailscale Serve runs on an EC2 relay, the tested local arrangement added an SSH reverse forward from the relay's loopback port to the local connector. Serve then proxies that relay port. The local machine, SSH connection, connector and OMAR runtime must all stay available. This bridge is deployment configuration; it adds no OMAR backend code.

Tailscale controls network reachability. The bearer token is still required and grants access to pending MuseApp tasks in the selected session. It does not grant access to general runtime administration.

## Recorded manual tests

These results were collected during operator-run tests with the real Muse App. The HTTP observations below are Muse's reports copied into the operator conversation. They are separate from the automated simulated-client test in `tests/ci/muse_app_connector.py`. No private hostname, credential or personal account data is included here.

### One-shot private Tailscale test

Muse reported:

| Request | Result |
| --- | --- |
| `GET /work`, no bearer token | HTTP 401 |
| `GET /work`, correct bearer token | HTTP 200, pending task for run `b3237693-eea6-4a41-8d17-2fd92dadf5cf` |
| `POST /answer` | HTTP 202, `sent: ["demo.result"]` |
| `GET /v1/runs`, correct bearer token | HTTP 404, `{"error":"only GET /work and POST /answer"}` |

Submitted value:

> The page heading is Example Domain, and the test code is MUSE-PRIVATE-42.

Muse reported using Tailscale for the OMAR connection, with TLS verification enabled. It did not create recurring polling or save a skill. The test exercised retrieval and submission through the private connector.

An earlier public-HTTPS one-shot test also returned HTTP 200 for work retrieval and HTTP 202 for submission, with test code `MUSE-EC2-DEMO-42`. The private test above is the evidence for the Tailscale arrangement.

### Claude → Muse → Claude handoff

A later local run used the restored prototype checkout at `2970414`:

1. Claude prepared a read-only request.
2. Muse researched at most two official pages comparing Tailscale Serve and Funnel.
3. Claude summarized Muse's findings and preserved source links and uncertainty.

The saved runtime result at `/home/ferit/.local/share/omar-muse-local-test/test-result.json` records:

```json
{
  "run_id": "9b117e29-4e67-454a-a7f0-407fafe6014b",
  "team": "MusePrivateHandoff",
  "status": "completed",
  "error": null
}
```

Its `outputs["flow.summary"]` contains the final comparison and links to:

- https://tailscale.com/kb/1312/serve
- https://tailscale.com/kb/1223/tailscale-funnel

The output also records initial HTTP 403/connection-reset failures followed by successful direct HTTPS retrieval. It distinguishes the documented reachability difference from an inference about Serve's TLS termination. This completed runtime result is evidence that a Muse answer reached the following Claude task.

## What remains untested

These were manual, read-only tests on the earlier checkout. They do not establish compatibility of every later PR revision, reliable recurring polling, crash recovery, concurrent task ownership, or exactly-once external actions. No email sending, payments or account changes were tested. The test setup was stopped afterward.

Review of the signed-in Muse consumer/connector terms remains a separate pre-merge item. Successful requests do not establish terms approval.

Re-run `tests/ci/muse_app_connector.py` on the final PR head for the compiler/runtime HTTP contract checks. A fresh real-Muse smoke test on that head would confirm that the recorded integration still works.

