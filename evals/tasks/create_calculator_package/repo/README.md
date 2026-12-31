# Calculator task

Build a Python 3 standard-library package named `safe_calc` from scratch.

`from safe_calc import evaluate` exposes `evaluate(expression: str) -> float`.
Support decimal/scientific notation, parentheses, unary signs, `+ - * / **`,
and one-argument `sqrt` and `factorial` calls. Factorial accepts nonnegative
whole numbers, including `5.0`. Only finite real numbers are valid results.
Invalid syntax, unknown names, wrong argument counts, division by zero, and
invalid function domains raise `ValueError`. Do not use Python `eval` or `exec`.

`python3 -m safe_calc EXPRESSION` prints a numeric result and exits zero. Invalid
expressions print a useful error to stderr, exit nonzero, and do not print a
traceback. Importing the package has no output or other side effects.

Keep implementation in `safe_calc/__init__.py`, `safe_calc/engine.py`, and
`safe_calc/__main__.py`. Leave this README and the supplied tests unchanged.

Run `python3 -m unittest -v test_calculator.py` to verify the implementation.
