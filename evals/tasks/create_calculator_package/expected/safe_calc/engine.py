import ast
import math
import operator


OPERATORS = {
    ast.Add: operator.add,
    ast.Sub: operator.sub,
    ast.Mult: operator.mul,
    ast.Div: operator.truediv,
    ast.Pow: operator.pow,
}


def _number(node):
    if isinstance(node, ast.Constant) and type(node.value) in (int, float):
        return node.value
    if isinstance(node, ast.UnaryOp):
        if isinstance(node.op, ast.UAdd):
            return _number(node.operand)
        if isinstance(node.op, ast.USub):
            return -_number(node.operand)
    if isinstance(node, ast.BinOp) and type(node.op) in OPERATORS:
        return OPERATORS[type(node.op)](_number(node.left), _number(node.right))
    if isinstance(node, ast.Call) and isinstance(node.func, ast.Name):
        if len(node.args) != 1 or node.keywords:
            raise ValueError("functions take one argument")
        value = _number(node.args[0])
        if node.func.id == "sqrt":
            return math.sqrt(value)
        if node.func.id == "factorial":
            if value < 0 or value != int(value):
                raise ValueError("factorial requires a nonnegative whole number")
            return math.factorial(int(value))
    raise ValueError("unsupported expression")


def evaluate(expression: str) -> float:
    try:
        result = float(_number(ast.parse(expression.strip(), mode="eval").body))
    except (SyntaxError, TypeError, ZeroDivisionError, OverflowError) as error:
        raise ValueError(str(error)) from None
    if not math.isfinite(result):
        raise ValueError("result must be finite")
    return result
