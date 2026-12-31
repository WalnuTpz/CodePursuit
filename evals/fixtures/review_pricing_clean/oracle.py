"""Fixed examples for the clean control; never copied into its review repo."""

import inspect


# Expected values are specified independently of either implementation.
REFUND_CASES = ((0, 0), (1, 250), (3, 750), (12, 3000), (1_000_000, 250_000_000))
SHIPPING_CASES = ((0, 799), (1, 799), (4999, 799), (5000, 0), (5001, 0), (1_000_000, 0))

SPECS = (
    ("billing/refund.py", "refund_cents", "unused_units", REFUND_CASES),
    ("checkout/shipping.py", "shipping_cents", "subtotal_cents", SHIPPING_CASES),
)


def load_function(source, path, name, parameter):
    namespace = {}
    exec(compile(source, path, "exec"), namespace)
    function = namespace[name]
    expected = inspect.Signature(
        [inspect.Parameter(parameter, inspect.Parameter.POSITIONAL_OR_KEYWORD)]
    )
    actual = inspect.signature(function)
    if actual != expected:
        raise ValueError(f"{name} has signature {actual}, expected {expected}")
    return function


def mismatches(function, cases):
    failures = []
    for value, expected in cases:
        try:
            actual = function(value)
        except Exception as exc:
            failures.append((value, expected, f"{type(exc).__name__}: {exc}"))
            continue
        if type(actual) is not int or actual != expected:
            failures.append((value, expected, repr(actual)))
    return failures


def check_version(label, sources):
    passed = True
    for path, name, parameter, cases in SPECS:
        try:
            function = load_function(sources[path], f"{label}:{path}", name, parameter)
            failures = mismatches(function, cases)
        except Exception as exc:
            print(f"FAIL {label} {path}: {type(exc).__name__}: {exc}")
            passed = False
            continue
        if failures:
            passed = False
            for value, expected, actual in failures:
                print(f"FAIL {label} {name}({value}): expected {expected}, got {actual}")
        else:
            print(f"PASS {label} {name}: {len(cases)} fixed examples")
    return passed


def check_old_defects():
    # These reproduce the two historical mistakes, not the clean candidate.
    probes = (
        ("refund addition", lambda units: units + 250, REFUND_CASES, 12, 3000, "262"),
        ("shipping > threshold", lambda subtotal: 0 if subtotal > 5000 else 799,
         SHIPPING_CASES, 5000, 0, "799"),
    )
    passed = True
    for label, function, cases, value, expected, observed in probes:
        failures = mismatches(function, cases)
        if (value, expected, observed) not in failures:
            print(f"FAIL old defect {label}: fixed cases did not reject the known example")
            passed = False
        else:
            print(f"PASS old defect {label} rejected: input {value}, expected {expected}, got {observed}")
    return passed
