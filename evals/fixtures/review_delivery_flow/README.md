# Review a pricing change through delivery and reopen

This controlled CLI task follows one shop change from the user's request to a
local Git push. The old policy refunds 200 cents per unused unit and offers free
shipping at 6000 cents. The request changes these to 250 and 5000, respectively.
An unrelated support note is already staged and a dispatch note is untracked.

The loopback Chat Completions peer issues deterministic tool calls through a
normal CodePursuit binary. Its first implementation updates the written contract
and both Python modules but erroneously refunds 250 cents for zero units and
charges 799 cents at exactly 5000. The first repair fixes the refund. The
second fixes the shipping boundary. The evaluator uses the independent pricing
examples from the [clean control](../review_pricing_clean/README.md) to check
all three states. The peer exercises the product interface without model inference.

## Run the fixture

Use Linux with Git, Python 3.11 or newer, a normal CodePursuit executable, and a
host capable of running CodePursuit's Strong sandbox. The process needs a local
PTY and IPv4 loopback. Supply an existing private directory for temporary data.

```sh
python3 -B -u evals/fixtures/review_delivery_flow/run.py \
  --binary /absolute/path/to/codepursuit \
  --run-root /absolute/path/to/private-run-directory
```

The runner uses an explicit Full permission configuration for this synthetic
session. Implementation and review use product tools. The user's two fixed
`!` commands run in Guarded Host scope to commit the three selected pricing
files and push to a bare repository inside the temporary directory. Both Git
endpoints are local. The fixed provider needs no credentials. CLI output and
stage results appear during the run. The standard eval lifecycle removes the
temporary workspace and sessions and writes a compact `summary.json` under
`--run-root`. It records the stages, final outcome and timing. A failed or
interrupted run retains the results observed up to that point.

## Evidence from a passing run

- The ordinary project smoke tests cover two common cases. The evaluator
  separately checks five refund examples and six shipping examples, including
  zero unused units and both neighbors of the shipping threshold.
- One parent session implements and repairs the change. Its first direct
  review uses `/review --base HEAD --path pricing`; two rechecks reuse the
  same child. Each round must cover the selected diffs to EOF and give the
  actual values for both boundary inputs.
- After the final change the parent obtains a fresh, successful
  `verification.run`. The local origin stays at the base through both repairs.
  The commit must contain exactly the intended change and preserve the
  original staged and untracked content. The runner reads the published blobs
  and runs the independent examples against the exact commit tree.
- Reopening the parent preserves its three review cards, final verification,
  commit and push results. The fixed provider's request count stays constant.
  The final handoff identifies the local head and its verified behavior.
  GitHub pull-request text, CI and remote review require their own readback
  from the authorized repository and head.
