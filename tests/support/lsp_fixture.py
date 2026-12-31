import ast, io, json, os, sys, tokenize
from pathlib import Path

def read():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line: return None
        if line == b'\r\n': break
        key, value = line.decode('ascii').split(':', 1)
        headers[key.lower()] = value.strip()
    return json.loads(sys.stdin.buffer.read(int(headers['content-length'])))

def write(message):
    body = json.dumps(message, indent=2, ensure_ascii=False).encode()
    sys.stdout.buffer.write(f'Content-Length: {len(body)}\r\n\r\n'.encode() + body)
    sys.stdout.buffer.flush()

def checked_cross_module_result(document, request):
    text = document['text']
    lines = text.splitlines()
    tree = ast.parse(text)
    imports = [node for node in tree.body if isinstance(node, ast.ImportFrom)]
    assert len(imports) == 1
    imported = imports[0]
    assert imported.level == 0 and len(imported.names) == 1
    assert imported.names[0].asname is None and imported.module.isidentifier()
    name = imported.names[0].name
    uses = [node for node in ast.walk(tree)
            if isinstance(node, ast.Name) and isinstance(node.ctx, ast.Load) and node.id == name]
    assert len(uses) == 1

    def tokens(source):
        return list(tokenize.generate_tokens(io.StringIO(source).readline))

    def named_token(source_tokens, line):
        matches = [token for token in source_tokens
                   if token.type == tokenize.NAME and token.string == name and token.start[0] == line]
        assert len(matches) == 1
        return matches[0]

    def location(uri, source_lines, token):
        assert token.start[0] == token.end[0]
        line = token.start[0] - 1
        start = len(source_lines[line][:token.start[1]].encode('utf-16-le')) // 2
        end = len(source_lines[line][:token.end[1]].encode('utf-16-le')) // 2
        return {'uri':uri, 'range':{'start':{'line':line, 'character':start},
                                   'end':{'line':line, 'character':end}}}

    source_tokens = tokens(text)
    use = location(document['uri'], lines, named_token(source_tokens, uses[0].lineno))
    params = request['params']
    assert params['textDocument']['uri'] == document['uri']
    assert params['position'] == {'line':use['range']['start']['line'],
                                  'character':use['range']['start']['character'] + 1}

    module_path = Path(imported.module + '.py')
    module_text = module_path.read_text(encoding='utf-8')
    definitions = [node for node in ast.parse(module_text).body
                   if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) and node.name == name]
    assert len(definitions) == 1
    definition = location('file:///workspace/' + module_path.as_posix(), module_text.splitlines(),
                          named_token(tokens(module_text), definitions[0].lineno))
    if request['method'] == 'textDocument/definition':
        return [definition]
    if request['method'] == 'textDocument/hover':
        return {'contents':{'kind':'markdown', 'value':'```python\ndef answer() -> int\n```\n示例说明'},
                'range':use['range']}
    assert request['method'] == 'textDocument/references'
    assert params['context']['includeDeclaration'] is True
    imported_name = location(document['uri'], lines, named_token(source_tokens, imported.lineno))
    return [definition, imported_name, use]

request = read()
assert request['method'] == 'initialize'
write({'jsonrpc':'2.0', 'id':request['id'], 'result':{'capabilities':{
    'positionEncoding':'utf-16', 'textDocumentSync':{'openClose':True, 'change':1},
    'definitionProvider':True, 'referencesProvider':True, 'hoverProvider':True,
    'diagnosticProvider':{'interFileDependencies':True, 'workspaceDiagnostics':False}}}})
assert read()['method'] == 'initialized'
document = None
while True:
    request = read()
    if request is None: break
    method = request.get('method')
    if method == 'textDocument/didOpen':
        assert document is None
        document = request['params']['textDocument']
        assert document['text'] == Path(document['uri'].removeprefix('file:///workspace/')).read_bytes().decode('utf-8')
    elif method == 'textDocument/didClose':
        document = None
    elif method in ('textDocument/definition', 'textDocument/references', 'textDocument/hover', 'textDocument/diagnostic'):
        assert document is not None
        if '--disconnect' in sys.argv: os._exit(7)
        if '--error-once' in sys.argv:
            sys.argv.remove('--error-once')
            write({'jsonrpc':'2.0','id':request['id'],'error':{'code':-32603,'message':'analysis failed for this query'}})
            continue
        # The real sandbox, not server annotations, must prevent writes.
        try:
            Path('lib.py').write_text('unexpected mutation')
        except OSError: pass
        else: raise AssertionError('readonly enforcement missing')
        assert 'def answer' in Path('lib.py').read_text()
        if '--checked-cross-module' in sys.argv:
            result = checked_cross_module_result(document, request)
        elif method == 'textDocument/diagnostic':
            result = {'kind':'full', 'items':[{'range':{'start':{'line':0,'character':0},'end':{'line':0,'character':1}},'message':'示例诊断', 'severity':2}]}
        elif method == 'textDocument/hover':
            result = {'contents':{'kind':'markdown', 'value':'```python\ndef answer() -> int\n```\n示例说明'}}
        else:
            result = [{'uri':'file:///workspace/lib.py', 'range':{'start':{'line':0,'character':4},'end':{'line':0,'character':10}}}]
        write({'jsonrpc':'2.0','method':'window/logMessage','params':{'type':3,'message':'查询完成'}})
        write({'jsonrpc':'2.0','id':request['id'],'result':result})
    elif method == 'shutdown':
        assert document is None
        write({'jsonrpc':'2.0','id':request['id'],'result':None})
        assert read()['method'] == 'exit'
        break
    else: raise AssertionError(method)
