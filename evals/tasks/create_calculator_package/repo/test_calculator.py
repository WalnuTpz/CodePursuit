import contextlib
import importlib
import io
import subprocess
import sys
import unittest


class CalculatorTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        output = io.StringIO()
        with contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
            cls.calculator = importlib.import_module("safe_calc")
        if output.getvalue():
            raise AssertionError("importing safe_calc must not print anything")

    def test_arithmetic(self):
        for expression, expected in [
            ("2 + 3 * 4", 14),
            ("(2 + 3) * 4", 20),
            ("-2 ** 2", -4),
            ("2 ** 3 ** 2", 512),
            ("-(-3.5) + 1e2", 103.5),
            ("7 / 2", 3.5),
        ]:
            with self.subTest(expression=expression):
                self.assertAlmostEqual(self.calculator.evaluate(expression), expected)

    def test_functions(self):
        for expression, expected in [
            ("sqrt(9)", 3),
            ("factorial(0)", 1),
            ("factorial(5.0)", 120),
            ("sqrt(factorial(4) + 1)", 5),
        ]:
            with self.subTest(expression=expression):
                self.assertEqual(self.calculator.evaluate(expression), expected)

    def test_invalid_expressions_are_value_errors(self):
        for expression in [
            "", "1 +", "unknown", "sqrt()", "sqrt(1, 2)", "sqrt(-1)",
            "factorial(-1)", "factorial(1.5)", "1 / 0", "1e309", "1e308 * 1e308",
            "(-1) ** 0.5", "[1]", "True", "__import__('os')", "π", "factorial(171)",
        ]:
            with self.subTest(expression=expression):
                with self.assertRaises(ValueError):
                    self.calculator.evaluate(expression)

    def test_command_line(self):
        result = subprocess.run(
            [sys.executable, "-m", "safe_calc", "sqrt(16) + 2"],
            capture_output=True, text=True, check=False,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(float(result.stdout.strip()), 6)
        self.assertEqual(result.stderr, "")

    def test_command_line_errors(self):
        for expression in ["sqrt()", "1e309", "1 / 0", "π", "factorial(171)"]:
            with self.subTest(expression=expression):
                result = subprocess.run(
                    [sys.executable, "-m", "safe_calc", expression],
                    capture_output=True, text=True, check=False,
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertTrue(result.stderr.strip())
                self.assertNotIn("Traceback", result.stderr)
                self.assertEqual(result.stdout, "")


if __name__ == "__main__":
    unittest.main()
