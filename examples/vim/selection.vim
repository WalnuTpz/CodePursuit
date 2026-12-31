" 在专用 Vim 进程中手动加载。配置、工作区、数据库和回环服务都应只用于合成任务。
if exists(':CodePursuitSend') || exists(':CodePursuitPreview') || exists(':CodePursuitInspect') || exists(':CodePursuitCancel')
  echoerr 'CodePursuit 命令已存在'
  finish
endif
let s:prompt = 'Explain only the selected code. Do not call tools.'
let s:busy = 0
let s:bin = $CP_BIN
let s:config = $CP_CONFIG

function! s:Prepare() abort
  if s:busy | throw '请等待当前操作结束，或用 :CodePursuitCancel 中断请求' | endif
  if s:bin !~# '^/' || !executable(s:bin) || s:config !~# '^/'
    throw '请用绝对路径设置 CP_BIN 和 CP_CONFIG'
  endif
  let raw = readfile(s:config, 'b')
  let c = json_decode(join(raw, "\n"))
  let p = get(c,'provider',{})
  if empty(trim(get(c,'session_id',''))) || c.session_id =~# '^-'
    throw 'session_id 必须非空，开头不能是 -，否则无法用 inspect 查询'
  endif
  if empty(trim(get(c,'workspace_id',''))) | throw '请设置 workspace_id' | endif
  for key in ['model','api_revision','destination_fingerprint','transport_options_fingerprint']
    if empty(trim(get(p,key,''))) | throw '请设置 provider.'.key | endif
  endfor
  if get(c,'schema_version',0) != 2 || get(c,'builtin_policy','') !=# 'read_only'
        \ || get(c,'approval_policy','') !=# 'deny'
        \ || get(c,'instruction_policy','') !=# 'disabled' || !empty(get(c, 'reference_directories'))
        \ || !empty(get(c, 'linked_workspace'))
    throw '需要独占的 v2 配置，使用 read_only、deny、disabled，移除额外工作区和参考目录'
  endif
  for key in ['mcp_servers','lsp_servers','after_edit']
    if !empty(get(c,key)) | throw '请先移除 '.key | endif
  endfor
  if get(p,'api_surface','') !=# 'chat_completions'
    throw '此示例要求显式设置 provider.api_surface 为 chat_completions'
  endif
  if get(p,'kind','') !=# 'custom' || get(p,'base_path','') !=# '/v1'
        \ || get(p,'origin','') !~# '^http://127\.0\.0\.1:[0-9]\+$' || get(p,'credential_env',v:null) isnot v:null
    throw '仅接受无凭据的 Custom Chat Completions，地址为 http://127.0.0.1:端口/v1'
  endif
  if !has_key(get(c,'egress',{}),'expires_at_unix_ms') | throw '请设置出站许可期限' | endif
  if get(c,'workspace_root','') !~# '^/' || get(c,'database_path','') !~# '^/' || !isdirectory(c.workspace_root)
    throw '请指定工作区和数据库的绝对路径'
  endif
  let root = resolve(fnamemodify(c.workspace_root, ':p'))
  let root = substitute(root, '/\?$', '/', '')
  if stridx(resolve(s:config), root) == 0 || stridx(resolve(c.database_path), root) == 0
    throw '请将配置和数据库放在工作区外'
  endif
  return {'raw':raw, 'config':c, 'root':root}
endfunction

function! s:Panel(r, lines) abort
  noautocmd keepalt botright new
  setlocal buftype=nofile bufhidden=wipe noswapfile nobuflisted nomodeline wrap
  setlocal statusline=CodePursuit
  let a:r.panel = bufnr()
  call setline(1, a:lines)
  setlocal nomodifiable
endfunction

function! s:Preview(first, last) abort
  let r = s:Prepare()
  if &buftype !=# '' || empty(expand('%')) || stridx(resolve(expand('%:p')), r.root) != 0
    throw '请在配置的工作区文件中选择文本'
  endif
  if &encoding !=# 'utf-8' || &selection !=# 'inclusive' || index(['v','V'],visualmode()) < 0
        \ || a:first != line("'<") || a:last != line("'>") || &virtualedit !=# ''
    throw '请用默认的 UTF-8、inclusive 和 v 或 V 选择文本'
  endif
  let lines = getline(a:first,a:last)
  let newline = visualmode() ==# 'V'
  if !newline
    let end = col("'>") - 1
    " v$ 可选到最后一个字符之后的换行，光标落在末字符上则不包含换行。
    let newline = end == strlen(lines[-1]) && a:last < line('$')
    let lines[-1] = strpart(lines[-1],0,end).matchstr(strpart(lines[-1],end),'^.')
    let lines[0] = strpart(lines[0], col("'<")-1)
  endif
  if !empty(filter(copy(lines), 'stridx(v:val, "\n") >= 0')) | throw '不支持 NUL' | endif
  let r.text = join(lines,"\n").(newline ? "\n" : '')
  if empty(r.text) | throw '选区为空' | endif
  let r.source = bufnr()
  let r.tick = b:changedtick
  let c = r.config
  call s:Panel(r, ['尚未发送。核对后在此执行 :CodePursuitSend，放弃用 :close',
        \ '配置 '.s:config, '会话 '.c.session_id.'  数据库 '.c.database_path,
        \ '服务 '.c.provider.origin.'/v1  配置模型 '.c.provider.model,
        \ '旧会话可能沿用其他模型。发送前按指南用 CLI /status 核对。', '只读工作区 '.r.root,
        \ 'deny / disabled。选区、会话历史和工具读取的项目内容可能发给本机服务并保存。',
        \ s:prompt, '选区（JSON 字符串，'.strlen(r.text).' 字节）', json_encode(r.text)])
  let b:preview = r
  let r.preview_tick = b:changedtick
  command -buffer CodePursuitSend call <SID>Start(b:preview, 0)
endfunction

function! s:Result(r, status) abort
  let raw = join(readfile(a:r.out),"\n")
  if empty(raw)
    return readfile(a:r.err,'',-1) + [a:r.inspect ? '未能读取会话记录' : '没有完整结果。请用 :CodePursuitInspect 核对会话，勿直接重发']
  endif
  let v = json_decode(raw)
  if get(v,'kind','') ==# 'run.outcome_unknown'
    throw '输入是否已接纳未知。先查会话和 /draft list，勿自动重发'
  elseif get(v,'kind','') ==# 'run.rejected'
    return ['未创建新轮次。provider_dispatched='.json_encode(v.provider_dispatched),
          \ v.problem.code.' '.v.problem.message, v.problem.remediation]
  endif
  if v.schema_version != 2 || v.session_id !=# a:r.config.session_id
    throw '结果版本或会话不符'
  endif
  let turn = v.runtime.turn
  if turn is v:null | return ['会话 '.v.session_id.' 暂无轮次'] | endif
  let m = v.current_attempt
  let info = ['会话 '.v.session_id, 'Turn '.turn.turn_id.'  '.turn.state]
  if type(m) != v:t_dict | return info + ['暂无模型请求记录'] | endif
  if has_key(m,'dispatch_not_started') | return info + ['本次未发送。'.m.dispatch_not_started.reason] | endif
  if m.outcome is v:null | return info + ['模型请求尚无终态，先核对记录'] | endif
  let cause = type(m.terminal_cause) == v:t_dict ? m.terminal_cause : {}
  call add(info, '模型请求 '.m.outcome.' '.get(cause,'class',get(cause,'kind','')))
  if m.outcome ==# 'outcome_unknown'
    return info + ['远端结果未知，可能已执行。请核实服务记录，勿直接重发。']
  endif
  if a:r.inspect || a:status || turn.state !=# 'committed' || m.outcome !=# 'completed'
    return info
  endif
  let rows = map(v.items, 'v:val.content')
  call filter(rows, 'get(v:val.value,"turn_id","") ==# turn.turn_id')
  let users = filter(copy(rows), 'v:val.kind ==# "user"')
  let answers = filter(copy(rows), 'v:val.kind ==# "assistant" && v:val.value.attempt_id ==# m.attempt_id')
  if len(users) != 1 || users[0].value.text !=# s:prompt || len(users[0].value.attachments) != 1
        \ || users[0].value.attachments[0].digest_sha256 !=# sha256(a:r.text)
        \ || !empty(filter(rows,'index(["tool","tool_rejected"],v:val.kind) >= 0'))
        \ || len(answers) != 1 || empty(answers[0].value.text)
    return info + ['无法核实选区或唯一的无工具回答，请检查会话']
  endif
  return info + ['已核对选区和本轮回答'] + split(answers[0].value.text,"\n")
endfunction

function! s:Finish(r, job, status) abort
  try
    let lines = s:Result(a:r, a:status)
  catch
    let lines = [v:exception]
  finally
    let s:busy = 0
    call delete(a:r.path)
    call delete(a:r.out)
    call delete(a:r.err)
  endtry
  if getbufvar(a:r.panel,'&buftype') !=# 'nofile' | echo '操作已结束，用 :CodePursuitInspect 查询' | return | endif
  call setbufvar(a:r.panel,'&modifiable',1)
  let label = a:r.inspect ? '本地查询退出码 ' : '任务退出码 '
  call setbufline(a:r.panel,1,[label.a:status] + lines)
  call setbufvar(a:r.panel,'&modifiable',0)
endfunction

function! s:Start(r, inspect) abort
  if s:busy | throw '已有操作在运行' | endif
  let a:r.inspect = a:inspect
  if a:inspect
    call s:Panel(a:r, ['正在读取本地会话'])
    let args = ['--json',a:r.config.session_id]
  else
    if a:r.config.egress.expires_at_unix_ms <= localtime()*1000
      throw '出站许可已过期，请检查配置并重新预览'
    endif
    if getbufvar(a:r.source,'changedtick') != a:r.tick || b:changedtick != a:r.preview_tick
          \ || readfile(s:config,'b') !=# a:r.raw
      throw '缓冲区或配置已变更，请重新预览'
    endif
    delcommand -buffer CodePursuitSend
    unlet b:preview
    setlocal modifiable
    call deletebufline(bufnr(),1,'$')
    call setline(1,'等待模型。中断用 :CodePursuitCancel')
    setlocal nomodifiable
    let args = ['--json','--attach-stdin','--',s:prompt]
  endif
  let a:r.path = tempname()
  let a:r.out = tempname()
  let a:r.err = tempname()
  " 使用预览时核过的原始配置，避免子进程重新打开已改变的文件。
  call writefile(a:r.raw,a:r.path,'b')
  let argv = [s:bin,a:inspect ? 'inspect' : 'run','--config',a:r.path] + args
  let s:job = job_start(argv, {'out_io':'file','out_name':a:r.out,'err_io':'file','err_name':a:r.err,
        \ 'exit_cb':function('s:Finish',[a:r])})
  if job_status(s:job) ==# 'fail' | call delete(a:r.path) | throw '无法启动 CodePursuit' | endif
  let s:busy = 1
  if !a:inspect | call ch_sendraw(s:job,a:r.text) | endif
  call ch_close_in(s:job)
endfunction

command -range CodePursuitPreview call <SID>Preview(<line1>,<line2>)
command CodePursuitInspect call <SID>Start(<SID>Prepare(), 1)
command CodePursuitCancel if s:busy | call job_stop(s:job, 'int') | endif
