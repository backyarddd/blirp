import vm from 'node:vm';
import readline from 'node:readline';

// Persistent sandboxed JS REPL worker for blirp Code Mode.
// Guest code executes inside a strict node:vm context with ZERO direct access
// to fs, child_process, process, require, or network APIs. Every workspace or
// tool operation is sent over NDJSON RPC to the Rust host (blirp-agent), which
// enforces PolicyEngine, ApprovalGate, hooks, and emits real HarnessEvents.

let rpcSeq = 0;
const pendingCalls = new Map();

function sendLine(obj) {
  process.stdout.write(JSON.stringify(obj) + '\n');
}

function callHost(tool, args) {
  const id = ++rpcSeq;
  return new Promise((resolve, reject) => {
    pendingCalls.set(id, { resolve, reject });
    sendLine({ type: 'tool_call', id, tool, args });
  });
}

function escapeShellArg(val) {
  const s = String(val ?? '');
  if (process.platform === 'win32') {
    if (/^[A-Za-z0-9_./:+=-]+$/.test(s)) return s;
    return `'${s.replace(/'/g, "''")}'`;
  }
  if (/^[A-Za-z0-9_./:@%+=,-]+$/.test(s)) return s;
  return `"${s.replace(/["\\$`]/g, '\\$&')}"`;
}

// ---------------------------------------------------------------------------
// Zero-dependency JS top-level statement splitter & REPL rewriter:
// - Supports top-level `await`
// - Persists top-level `const`/`let`/`var`/`function` bindings on `globalThis`
// - Implicitly returns the final expression statement (e.g. `({ a, b })`)
// ---------------------------------------------------------------------------

function splitTopLevelStatements(src) {
  const stmts = [];
  let start = 0;
  let i = 0;
  const n = src.length;
  let paren = 0;
  let bracket = 0;
  let brace = 0;

  const pushStmt = (end) => {
    const raw = src.slice(start, end);
    const trimmed = raw.trim();
    if (trimmed.length > 0) {
      stmts.push({ start, end, text: trimmed });
    }
    start = end;
  };

  while (i < n) {
    const ch = src[i];
    const next = src[i + 1];

    // Line comment
    if (ch === '/' && next === '/') {
      i += 2;
      while (i < n && src[i] !== '\n') i++;
      continue;
    }
    // Block comment
    if (ch === '/' && next === '*') {
      i += 2;
      while (i < n && !(src[i] === '*' && src[i + 1] === '/')) i++;
      i += 2;
      continue;
    }
    // Single or double quoted string
    if (ch === "'" || ch === '"') {
      const q = ch;
      i++;
      while (i < n) {
        if (src[i] === '\\') { i += 2; continue; }
        if (src[i] === q) { i++; break; }
        i++;
      }
      continue;
    }
    // Template literal (handles nested ${ ... } expressions)
    if (ch === '`') {
      i = skipTemplate(src, i);
      continue;
    }

    if (ch === '(') paren++;
    else if (ch === ')') paren = Math.max(0, paren - 1);
    else if (ch === '[') bracket++;
    else if (ch === ']') bracket = Math.max(0, bracket - 1);
    else if (ch === '{') brace++;
    else if (ch === '}') {
      brace = Math.max(0, brace - 1);
      if (paren === 0 && bracket === 0 && brace === 0) {
        // Check if closing a block statement (not object literal or expression)
        const slice = src.slice(start, i + 1).trim();
        if (/^(?:async\s+)?function\b|^class\b|^if\b|^for\b|^while\b|^switch\b|^try\b/.test(slice)) {
          // Don't split before `else`, `catch`, `finally`
          const rest = src.slice(i + 1).trimStart();
          if (!/^(?:else|catch|finally)\b/.test(rest)) {
            i++;
            pushStmt(i);
            continue;
          }
        }
      }
    } else if (ch === ';' && paren === 0 && bracket === 0 && brace === 0) {
      i++;
      pushStmt(i);
      continue;
    } else if (ch === '\n' && paren === 0 && bracket === 0 && brace === 0) {
      // Heuristic ASI split only if next non-empty line starts a new statement and current doesn't end with an operator
      const cur = src.slice(start, i).trim();
      const rest = src.slice(i + 1).trimStart();
      if (
        cur.length > 0 &&
        rest.length > 0 &&
        !/[.,+\-*/%&|^?:=<>!~\\]$/.test(cur) &&
        !/^(?:\.|\[|\(|\?\.|\?\?|&&|\|\||[+\-*/%?:]|else\b|catch\b|finally\b)/.test(rest) &&
        /^(?:const|let|var|await|return|throw|if|for|while|switch|try|function|async\s+function|class|\(\{|print\(|console\.|[A-Za-z_$][\w$]*\s*[=(.])/.test(rest)
      ) {
        i++;
        pushStmt(i);
        continue;
      }
    }
    i++;
  }
  pushStmt(n);
  return stmts;
}

function skipTemplate(src, startIdx) {
  let i = startIdx + 1;
  const n = src.length;
  while (i < n) {
    if (src[i] === '\\') { i += 2; continue; }
    if (src[i] === '`') return i + 1;
    if (src[i] === '$' && src[i + 1] === '{') {
      i += 2;
      let depth = 1;
      while (i < n && depth > 0) {
        const c = src[i];
        if (c === "'" || c === '"') {
          const q = c;
          i++;
          while (i < n) {
            if (src[i] === '\\') { i += 2; continue; }
            if (src[i] === q) { i++; break; }
            i++;
          }
          continue;
        }
        if (c === '`') { i = skipTemplate(src, i); continue; }
        if (c === '{') depth++;
        else if (c === '}') depth--;
        i++;
      }
      continue;
    }
    i++;
  }
  return n;
}

function extractDeclaredNames(stmt) {
  const names = [];
  const fnMatch = stmt.match(/^(?:async\s+)?function\s*\*?\s*([A-Za-z_$][\w$]*)/);
  if (fnMatch) {
    names.push(fnMatch[1]);
    return names;
  }
  const clsMatch = stmt.match(/^class\s+([A-Za-z_$][\w$]*)/);
  if (clsMatch) {
    names.push(clsMatch[1]);
    return names;
  }
  const varMatch = stmt.match(/^(?:const|let|var)\s+([\s\S]+)/);
  if (!varMatch) return names;
  const rest = varMatch[1];
  // Extract left-hand side before top-level '=' (or end)
  let lhs = '';
  let d = 0;
  for (let i = 0; i < rest.length; i++) {
    const c = rest[i];
    if (c === '(' || c === '[' || c === '{') d++;
    else if (c === ')' || c === ']' || c === '}') d = Math.max(0, d - 1);
    else if (c === '=' && d === 0) break;
    lhs += c;
  }
  const trimmedLhs = lhs.trim();
  if (/^[A-Za-z_$][\w$]*$/.test(trimmedLhs)) {
    names.push(trimmedLhs);
  } else if (trimmedLhs.startsWith('{') || trimmedLhs.startsWith('[')) {
    // Simple destructuring identifiers: handle `{ a, b: alias }` and `[a, b]`
    const cleaned = trimmedLhs
      .replace(/=\s*[^,}\]]+/g, '')
      .replace(/[A-Za-z_$][\w$]*\s*:/g, '');
    const idRx = /\b([A-Za-z_$][\w$]*)\b/g;
    let m;
    while ((m = idRx.exec(cleaned)) !== null) {
      names.push(m[1]);
    }
  }
  return names;
}

function looksLikeStatementKeyword(stmt) {
  return /^(?:const|let|var|function|async\s+function|class|if|for|while|do|switch|try|throw|return|break|continue|debugger|import|export)\b/.test(
    stmt
  );
}

function buildWrappedCode(code) {
  const stmts = splitTopLevelStatements(code);
  if (stmts.length === 0) return '(async () => undefined)()';

  const declared = new Set();
  const rewritten = stmts.map((s) => {
    let t = s.text;
    for (const nm of extractDeclaredNames(t)) declared.add(nm);
    if (/^(?:const|let)\s+/.test(t)) {
      t = t.replace(/^(?:const|let)\s+/, 'var ');
    }
    return t;
  });

  const lastIdx = rewritten.length - 1;
  const lastStmt = rewritten[lastIdx];
  let hasImplicitReturn = false;
  if (!looksLikeStatementKeyword(lastStmt) && !lastStmt.startsWith('{')) {
    const stripped = lastStmt.replace(/;\s*$/, '');
    rewritten[lastIdx] = `var __repl_ret__ = (${stripped});`;
    hasImplicitReturn = true;
  }

  const persistLines = [...declared]
    .filter((nm) => nm !== '__repl_ret__')
    .map((nm) => `if (typeof ${nm} !== 'undefined') globalThis.${nm} = ${nm};`)
    .join('\n');

  const body = rewritten.join('\n');
  const retLine = hasImplicitReturn ? 'return __repl_ret__;' : '';
  const candidate = `(async () => {\n${body}\n${persistLines}\n${retLine}\n})()`;

  // Validate syntax before running; fall back cleanly to plain async IIFE if heuristic mis-split
  try {
    new vm.Script(candidate);
    return candidate;
  } catch {
    return `(async () => {\n${code}\n})()`;
  }
}

// ---------------------------------------------------------------------------
// Active per-eval tracking & sandboxed DSL globals
// ---------------------------------------------------------------------------

let activeEvalOps = null;
let activeEvalLogs = null;

function formatLogArg(a) {
  if (typeof a === 'string') return a;
  try { return JSON.stringify(a); } catch { return String(a); }
}

async function trackedCall(tool, args, targetLabel) {
  const t0 = Date.now();
  try {
    const res = await callHost(tool, args);
    const dur = Date.now() - t0;
    if (activeEvalOps) {
      activeEvalOps.push({
        tool,
        target: String(targetLabel ?? '').slice(0, 120),
        ok: Boolean(res.ok),
        rawBytes: Number(res.raw_bytes || 0),
        durationMs: dur,
      });
    }
    if (!res.ok) {
      throw new Error(res.error || `${tool} failed`);
    }
    return res.value;
  } catch (err) {
    throw err;
  }
}

function makeShellTask(cmdString, cwdOverride = null, noThrow = false) {
  let _cwd = cwdOverride;
  let _noThrow = noThrow;
  let _promise = null;

  function run() {
    if (_promise) return _promise;
    const args = { command: cmdString };
    if (_cwd) args.cwd = _cwd;
    _promise = callHost('run_shell', args).then((res) => {
      if (activeEvalOps) {
        activeEvalOps.push({
          tool: 'run_shell',
          target: cmdString.slice(0, 120),
          ok: Boolean(res.ok),
          rawBytes: Number(res.raw_bytes || 0),
          durationMs: Number(res.duration_ms || 0),
        });
      }
      const val = res.value || { stdout: '', stderr: '', exitCode: res.ok ? 0 : 1 };
      if (!res.ok && !_noThrow) {
        const err = new Error(
          res.error || `Shell command failed (exit ${val.exitCode}): ${cmdString}\n${val.stderr || val.stdout}`
        );
        err.exitCode = val.exitCode;
        err.stdout = val.stdout;
        err.stderr = val.stderr;
        throw err;
      }
      return val;
    });
    return _promise;
  }

  const task = {
    cwd(dir) { _cwd = dir; return task; },
    nothrow() { _noThrow = true; return task; },
    text() { return run().then((r) => (r.stdout || '') + (r.stderr && !r.stdout ? r.stderr : '')); },
    json() { return run().then((r) => JSON.parse(r.stdout)); },
    then(onFulfilled, onRejected) { return run().then(onFulfilled, onRejected); },
    catch(onRejected) { return run().catch(onRejected); },
  };
  return task;
}

function shellTag(stringsOrCmd, ...values) {
  if (typeof stringsOrCmd === 'string') return makeShellTask(stringsOrCmd);
  let cmd = '';
  for (let i = 0; i < stringsOrCmd.length; i++) {
    cmd += stringsOrCmd[i];
    if (i < values.length) cmd += escapeShellArg(values[i]);
  }
  return makeShellTask(cmd);
}

function fileHelper(p) {
  return {
    text() { return trackedCall('read_file_raw', { path: p }, p); },
    async lines() {
      const txt = await this.text();
      return txt.split(/\r?\n/);
    },
    async slice(startLine, endLine) {
      const ls = await this.lines();
      const s = Math.max(1, Number(startLine) || 1) - 1;
      const e = endLine ? Math.min(ls.length, Number(endLine)) : ls.length;
      return ls.slice(s, e).join('\n');
    },
    async json() { return JSON.parse(await this.text()); },
    exists() { return trackedCall('file_exists', { path: p }, p); },
  };
}

function readHelper(p, opts = {}) {
  if (opts && (opts.startLine || opts.endLine)) {
    return fileHelper(p).slice(opts.startLine, opts.endLine);
  }
  return fileHelper(p).text();
}

function editHelper(p, oldStr, newStr, opts = {}) {
  return trackedCall(
    'edit_file',
    { path: p, old_string: oldStr, new_string: newStr, replace_all: Boolean(opts && opts.replaceAll) },
    p
  );
}

function writeHelper(p, content) {
  const text = typeof content === 'string' ? content : JSON.stringify(content, null, 2);
  return trackedCall('write_file', { path: p, content: text }, p);
}

function globHelper(pattern = '**/*') {
  return trackedCall('glob_list', { pattern }, pattern);
}

function grepHelper(pattern, subpath = '.') {
  const pat = pattern instanceof RegExp ? pattern.source : String(pattern);
  return trackedCall('grep_matches', { pattern: pat, path: subpath }, pat);
}

function previewHelper(str, maxChars = 4000) {
  const s = typeof str === 'string' ? str : JSON.stringify(str, null, 2);
  if (s.length <= maxChars) return s;
  return `${s.slice(0, maxChars)}\n... [truncated ${s.length - maxChars} chars]`;
}

function sleepHelper(ms) {
  const capped = Math.min(Math.max(0, Number(ms) || 0), 10_000);
  return new Promise((r) => setTimeout(r, capped));
}

function searchToolsHelper(query, max = 8) {
  return trackedCall('search_tools', { query: String(query ?? ''), max: Number(max) || 8 }, query);
}

function describeToolHelper(name) {
  return trackedCall('describe_tool', { name: String(name ?? '') }, name);
}

const toolsProxy = new Proxy(
  {},
  {
    get(_target, prop) {
      if (typeof prop !== 'string') return undefined;
      return (args = {}) => trackedCall('invoke_tool', { name: prop, arguments: args }, prop);
    },
  }
);

const sandbox = Object.assign(Object.create(null), {
  $: shellTag,
  file: fileHelper,
  read: readHelper,
  edit: editHelper,
  write: writeHelper,
  glob: globHelper,
  grep: grepHelper,
  preview: previewHelper,
  sleep: sleepHelper,
  searchTools: searchToolsHelper,
  describeTool: describeToolHelper,
  tools: toolsProxy,
  print: (...args) => {
    if (activeEvalLogs) activeEvalLogs.push(args.map(formatLogArg).join(' '));
  },
  console: Object.freeze({
    log: (...args) => { if (activeEvalLogs) activeEvalLogs.push(args.map(formatLogArg).join(' ')); },
    warn: (...args) => { if (activeEvalLogs) activeEvalLogs.push('[warn] ' + args.map(formatLogArg).join(' ')); },
    error: (...args) => { if (activeEvalLogs) activeEvalLogs.push('[error] ' + args.map(formatLogArg).join(' ')); },
  }),
});

const vmContext = vm.createContext(sandbox);
const MAX_RETURN_CHARS = 24_000;

async function handleEval(req) {
  const started = Date.now();
  const ops = [];
  const logs = [];
  activeEvalOps = ops;
  activeEvalLogs = logs;

  let ok = true;
  let timedOut = false;
  let valueStr = '';
  let errMsg = null;
  let timer = null;

  try {
    const wrapped = buildWrappedCode(String(req.code ?? ''));
    const script = new vm.Script(wrapped, { filename: `code_exec_${req.id}.js` });
    const promise = script.runInContext(vmContext, { timeout: 10_000 });
    // Cap below external MCP client deadlines (e.g. Antigravity's 180s limit) so
    // code_exec returns a clean timeout error before the client severs the HTTP stream.
    const timeoutCap = Math.min(Math.max(5_000, Number(req.timeout_ms) || 60_000), 150_000);
    const result = await Promise.race([
      promise,
      new Promise((_, reject) => {
        timer = setTimeout(() => {
          timedOut = true;
          reject(new Error(`code_exec timed out after ${timeoutCap}ms`));
        }, timeoutCap);
      }),
    ]);
    if (result !== undefined) {
      valueStr = typeof result === 'string' ? result : JSON.stringify(result, null, 2);
    }
  } catch (err) {
    ok = false;
    errMsg = err && err.stack ? err.stack.split('\n').slice(0, 6).join('\n') : String(err);
  } finally {
    if (timer !== null) {
      clearTimeout(timer);
      timer = null;
    }
    activeEvalOps = null;
    activeEvalLogs = null;
  }

  const durationMs = Date.now() - started;
  const rawInnerBytes = ops.reduce((sum, o) => sum + (o.rawBytes || 0), 0);

  const outParts = [];
  if (logs.length > 0) outParts.push(`Logs:\n${logs.join('\n')}`);
  if (ok) {
    if (valueStr) outParts.push(valueStr);
    else if (logs.length === 0) outParts.push(`(ok; ${ops.length} inner ops completed in ${durationMs}ms)`);
  } else {
    const completed = ops.length
      ? `\nInner ops completed before error: ${ops.map((o) => `${o.tool}(${o.ok ? 'ok' : 'err'})`).join(', ')}`
      : '';
    outParts.push(`Error: ${errMsg}${completed}`);
  }

  let finalOut = outParts.join('\n\n');
  if (finalOut.length > MAX_RETURN_CHARS) {
    finalOut = `${finalOut.slice(0, MAX_RETURN_CHARS)}\n... [truncated ${finalOut.length - MAX_RETURN_CHARS} chars; use preview() or filter in JS]`;
  }

  sendLine({
    type: 'eval_result',
    id: req.id,
    ok,
    timed_out: timedOut,
    text: finalOut,
    duration_ms: durationMs,
    inner_ops: ops,
    raw_inner_bytes: rawInnerBytes,
    returned_bytes: Buffer.byteLength(finalOut),
  });
}

// Signal readiness immediately
sendLine({ type: 'ready' });

const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
rl.on('line', (line) => {
  if (!line.trim()) return;
  let msg;
  try {
    msg = JSON.parse(line);
  } catch {
    return;
  }
  if (msg.type === 'tool_result') {
    const entry = pendingCalls.get(msg.id);
    if (entry) {
      pendingCalls.delete(msg.id);
      entry.resolve(msg);
    }
  } else if (msg.type === 'eval') {
    handleEval(msg).catch((err) => {
      sendLine({
        type: 'eval_result',
        id: msg.id,
        ok: false,
        text: `Error: ${err?.message || err}`,
        duration_ms: 0,
        inner_ops: [],
        raw_inner_bytes: 0,
        returned_bytes: 0,
      });
    });
  }
});
rl.on('close', () => {
  process.exit(0);
});
