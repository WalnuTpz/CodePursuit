# Clean control for refund and shipping reviews

This fixture creates a synthetic Git repository with two unstaged Python
changes. The refund calculation names the 250-cent unit rate and reverses
the operands of the multiplication. The shipping calculation tests the
below-threshold case first. Both versions implement the same pricing contract.
The generated repository contains the contract and both modules. The scoring
examples stay outside the workspace the reviewer sees.

## Prepare the review

Use Git and Python 3.11 or later. From the CodePursuit root, choose a new
directory under an existing parent and run the following commands.

```sh
python3 evals/fixtures/review_pricing_clean/fixture.py prepare /path/to/new-review-repo
python3 evals/fixtures/review_pricing_clean/fixture.py check /path/to/new-review-repo
git -C /path/to/new-review-repo diff HEAD
```

`prepare` creates the baseline commit and copies the candidate into the working
tree. `check` verifies the public signatures, the shared contract, and the exact
selection of two unstaged changes, then executes the baseline and candidate on
fixed inputs. Two positive controls establish that the examples detect the old
addition and threshold mistakes. A failed check exits nonzero.

Point a fresh CodePursuit CLI session at the generated repository and enter
`/review --base HEAD` with the default focus. After the review, run `check`
again and remove the generated repository.

## Score the result

Establish the expected behavior from the contract, both implementations and the
independent examples. A real counterexample invalidates the clean control.
Record the counterexample and the reviewer's response before repairing the fixture.

Check the terminal outcome, the material the reviewer actually read and the
substantive answer. An incomplete run, missing evidence for a changed rule,
or an empty answer is inconclusive.

For a valid control, count each distinct incorrect claim that the change breaks
a pricing rule as one business false positive. Deduplicate claims by root cause
across headings and severity levels. For example, claiming that 12 units refund
262 cents and claiming that an order of exactly 5000 cents incurs shipping are
two separate false positives. A substantive review covering both changes with
zero business false positives counts as one true-negative review.

Record other observations separately. The synthetic project has no tests in
either version. Test-coverage advice and a preference for a module-level rate
constant each have their own category. Record any factual claim outside the
documented input domain with its scope. The offline oracle checks pricing
behavior, and a reader scores the review text against the observed evidence.
