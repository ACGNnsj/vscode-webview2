'use strict';
// Windows four-dimensional benchmark runner comparing native-vscode against
// Electron VS Code on the same machine (Ticket #308 / Spec #307).
//
// Usage (Windows live collection):
//   node native-vscode/scripts/benchmark-electron.cjs \
//     --native-exe native-vscode/dist/native-vscode.exe \
//     --electron-exe "$LOCALAPPDATA/Programs/Microsoft VS Code/Code.exe" \
//     --workspace C:\path\to\repo \
//     --runs 5 --settle-ms 40000 \
//     --native-installer release/native-vscode-setup.exe \
//     --electron-installer VSCodeUserSetup-x64.exe \
//     --out-dir .scratch/benchmark
//
// Usage (offline recompute on any OS):
//   node native-vscode/scripts/benchmark-electron.cjs \
//     --from-samples samples.json \
//     --out-dir .scratch/benchmark

const fs = require('node:fs');
const path = require('node:path');
const { spawn, execFileSync } = require('node:child_process');
const { evaluateBenchmark, renderMarkdownReport, parseStartupPerfMarks } = require('./benchmark-lib.cjs');

function parseArgs(argv) {
  const opts = {
    nativeExe: null,
    electronExe: null,
    workspace: null,
    runs: 5,
    settleMs: 40000,
    nativeInstaller: null,
    electronInstaller: null,
    nativeDir: null,
    electronDir: null,
    nativeDataDir: null,
    outDir: path.join('.scratch', 'benchmark'),
    fromSamples: null,
    help: false,
  };

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    const next = () => {
      if (i + 1 >= argv.length) throw new Error(`Missing value for ${arg}`);
      return argv[++i];
    };
    switch (arg) {
      case '--native-exe': opts.nativeExe = next(); break;
      case '--electron-exe': opts.electronExe = next(); break;
      case '--workspace': opts.workspace = next(); break;
      case '--runs': opts.runs = Number.parseInt(next(), 10); break;
      case '--settle-ms': opts.settleMs = Number.parseInt(next(), 10); break;
      case '--native-installer': opts.nativeInstaller = next(); break;
      case '--electron-installer': opts.electronInstaller = next(); break;
      case '--native-dir': opts.nativeDir = next(); break;
      case '--electron-dir': opts.electronDir = next(); break;
      case '--native-data-dir': opts.nativeDataDir = next(); break;
      case '--out-dir': opts.outDir = next(); break;
      case '--from-samples': opts.fromSamples = next(); break;
      case '-h':
      case '--help': opts.help = true; break;
      default:
        throw new Error(`Unknown argument: ${arg}`);
    }
  }

  if (!Number.isInteger(opts.runs) || opts.runs < 1) {
    throw new Error('--runs must be a positive integer');
  }
  if (!Number.isInteger(opts.settleMs) || opts.settleMs < 0) {
    throw new Error('--settle-ms must be a non-negative integer');
  }
  return opts;
}

function getFileSizeBytes(filePath) {
  if (!filePath || !fs.existsSync(filePath)) return null;
  return fs.statSync(filePath).size;
}

function getDirectorySizeBytes(dirPath) {
  if (!dirPath || !fs.existsSync(dirPath)) return null;
  let total = 0;
  const stack = [dirPath];
  while (stack.length > 0) {
    const current = stack.pop();
    const entries = fs.readdirSync(current, { withFileTypes: true });
    for (const entry of entries) {
      const full = path.join(current, entry.name);
      if (entry.isDirectory()) {
        stack.push(full);
      } else if (entry.isFile()) {
        total += fs.statSync(full).size;
      }
    }
  }
  return total;
}

function readStartupPerf(dataDir) {
  if (!dataDir) return null;
  const perfPath = path.join(dataDir, 'rust-host', 'last-startup-perf.json');
  if (!fs.existsSync(perfPath)) return null;
  try {
    return JSON.parse(fs.readFileSync(perfPath, 'utf8'));
  } catch {
    return null;
  }
}

function classifyProcessRole(name, cmdLine, kind) {
  const n = String(name || '').toLowerCase();
  const cmd = String(cmdLine || '').toLowerCase();

  if (cmd.includes('--type=renderer')) return 'renderer';
  if (cmd.includes('--type=gpu-process')) return 'gpu';
  if (cmd.includes('--type=utility') || cmd.includes('network.mojom')) return 'utility';
  if (cmd.includes('extensionhost')) return 'extensionHost';
  if (cmd.includes('terminal-host') || cmd.includes('ptyhost')) return 'terminalHost';
  if (cmd.includes('filewatcher') || cmd.includes('watcher')) return 'fileWatcher';

  if (kind === 'native') {
    if (n.includes('native-vscode')) return 'host';
    if (n.includes('msedgewebview2')) return 'browser';
    if (n.includes('node')) return 'nodeOther';
  } else {
    if (n === 'code.exe' || n === 'code') return 'main';
  }
  return 'other';
}

/**
 * Queries the full process tree rooted at `rootPid` on Windows via PowerShell
 * using `PrivatePageCount` (maps to Win32 `PrivateUsage`, never raw RSS).
 */
function collectProcessTreePrivateUsage(rootPid, kind) {
  const psScript = `
$ErrorActionPreference = 'Stop'
$all = Get-CimInstance Win32_Process | Select-Object ProcessId, ParentProcessId, Name, CommandLine, PrivatePageCount
$children = @{}
foreach ($p in $all) {
  $pp = [int]$p.ParentProcessId
  if (-not $children.ContainsKey($pp)) { $children[$pp] = @() }
  $children[$pp] += $p
}
$byId = @{}
foreach ($p in $all) { $byId[[int]$p.ProcessId] = $p }
$root = [int]${Number(rootPid)}
$seen = @{}
$queue = New-Object System.Collections.Queue
if ($byId.ContainsKey($root)) { $queue.Enqueue($byId[$root]) }
$result = @()
while ($queue.Count -gt 0) {
  $cur = $queue.Dequeue()
  $id = [int]$cur.ProcessId
  if ($seen.ContainsKey($id)) { continue }
  $seen[$id] = $true
  $result += [PSCustomObject]@{
    pid = $id
    name = $cur.Name
    commandLine = $cur.CommandLine
    privateBytes = [int64]$cur.PrivatePageCount
  }
  if ($children.ContainsKey($id)) {
    foreach ($c in $children[$id]) { $queue.Enqueue($c) }
  }
}
$result | ConvertTo-Json -Compress -Depth 3
`.trim();

  const raw = execFileSync(
    'powershell.exe',
    ['-NoProfile', '-NonInteractive', '-Command', psScript],
    { encoding: 'utf8', maxBuffer: 16 * 1024 * 1024 }
  ).trim();
  if (!raw) return { totalPrivateBytes: 0, roles: {}, processes: [] };

  const parsed = JSON.parse(raw);
  const procs = Array.isArray(parsed) ? parsed : [parsed];
  const roles = {};
  let total = 0;
  for (const proc of procs) {
    const bytes = Number(proc.privateBytes) || 0;
    const role = classifyProcessRole(proc.name, proc.commandLine, kind);
    total += bytes;
    roles[role] = (roles[role] || 0) + bytes;
  }
  return { totalPrivateBytes: total, roles, processes: procs };
}

function killProcessTree(pid) {
  try {
    execFileSync('taskkill.exe', ['/PID', String(pid), '/T', '/F'], { stdio: 'ignore' });
  } catch {
    // Process may already have exited.
  }
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

async function waitForStartupPerf(dataDir, startedAtMs, timeoutMs) {
  const deadline = Date.now() + timeoutMs;
  const perfPath = path.join(dataDir, 'rust-host', 'last-startup-perf.json');
  while (Date.now() < deadline) {
    if (fs.existsSync(perfPath)) {
      const stat = fs.statSync(perfPath);
      if (stat.mtimeMs >= startedAtMs - 1000) {
        const parsed = parseStartupPerfMarks(readStartupPerf(dataDir));
        if (parsed && (parsed.didStartWorkbenchMs != null || parsed.windowReadyMs != null)) {
          return parsed;
        }
      }
    }
    await sleep(250);
  }
  return parseStartupPerfMarks(readStartupPerf(dataDir));
}

async function measureSide(kind, exe, dir, installer, dataDir, opts) {
  const coldStartMs = [];
  const warmStartMs = [];
  const secondWindowMs = [];
  const memorySteadyPrivateBytes = [];
  const memoryWindowDeltaPrivateBytes = [];
  let lastRoles = null;
  let lastStartupPerf = null;

  const totalRuns = opts.runs;
  for (let r = 0; r < totalRuns; r++) {
    const startedAt = Date.now();
    const env = { ...process.env, VSCODE_PERF_TIMING: '1' };
    const args = opts.workspace ? [opts.workspace] : [];
    const child = spawn(exe, args, { env, stdio: 'ignore' });
    try {
      let elapsedMs = null;
      if (kind === 'native' && dataDir) {
        const perf = await waitForStartupPerf(dataDir, startedAt, Math.max(opts.settleMs, 60000));
        if (perf) {
          lastStartupPerf = { marks: perf.marks };
          elapsedMs = perf.didStartWorkbenchMs ?? perf.windowReadyMs;
        }
      }
      await sleep(opts.settleMs);
      if (elapsedMs == null) elapsedMs = Date.now() - startedAt;

      if (r === 0) coldStartMs.push(elapsedMs);
      else warmStartMs.push(elapsedMs);

      const mem1 = collectProcessTreePrivateUsage(child.pid, kind);
      memorySteadyPrivateBytes.push(mem1.totalPrivateBytes);
      lastRoles = mem1.roles;

      if (opts.workspace) {
        const win2Start = Date.now();
        const win2 = spawn(exe, ['-n', opts.workspace], { env, stdio: 'ignore' });
        await new Promise((resolve) => {
          win2.once('exit', resolve);
          setTimeout(resolve, 15000);
        });
        await sleep(Math.min(opts.settleMs, 15000));
        const win2Elapsed = Date.now() - win2Start;
        const mem2 = collectProcessTreePrivateUsage(child.pid, kind);
        secondWindowMs.push(win2Elapsed);
        memoryWindowDeltaPrivateBytes.push(Math.max(0, mem2.totalPrivateBytes - mem1.totalPrivateBytes));
      }
    } finally {
      killProcessTree(child.pid);
      await sleep(1500);
    }
  }

  return {
    coldStartMs,
    warmStartMs,
    secondWindowMs,
    memorySteadyPrivateBytes,
    memorySteadyRoles: lastRoles,
    memoryWindowDeltaPrivateBytes,
    installerBytes: getFileSizeBytes(installer),
    extractedBytes: getDirectorySizeBytes(dir || (exe ? path.dirname(exe) : null)),
    startupPerf: lastStartupPerf,
  };
}

function writeReports(samples, outDir) {
  const report = evaluateBenchmark(samples);
  const markdown = renderMarkdownReport(report);
  fs.mkdirSync(outDir, { recursive: true });
  const jsonPath = path.join(outDir, 'benchmark-report.json');
  const mdPath = path.join(outDir, 'benchmark-report.md');
  fs.writeFileSync(jsonPath, JSON.stringify(report, null, 2) + '\n');
  fs.writeFileSync(mdPath, markdown);
  return { report, jsonPath, mdPath };
}

function printHelp() {
  console.log([
    'Usage: node native-vscode/scripts/benchmark-electron.cjs [options]',
    '',
    'Options:',
    '  --native-exe <path>           Path to native-vscode.exe',
    '  --electron-exe <path>         Path to Electron VS Code Code.exe',
    '  --workspace <path>            Workspace folder to open',
    '  --runs <n>                    Iterations per side (default: 5)',
    '  --settle-ms <ms>              Steady-state wait before memory sample (default: 40000)',
    '  --native-installer <path>     Path to native-vscode Setup/ZIP',
    '  --electron-installer <path>   Path to Electron VS Code installer',
    '  --native-dir <path>           Extracted native-vscode directory',
    '  --electron-dir <path>         Installed Electron VS Code directory',
    '  --native-data-dir <path>      native-vscode data root (for last-startup-perf.json)',
    '  --out-dir <path>              Output directory (default: .scratch/benchmark)',
    '  --from-samples <json>         Offline recompute report from recorded samples JSON',
  ].join('\n'));
}

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  if (opts.help) {
    printHelp();
    return;
  }

  if (opts.fromSamples) {
    const raw = fs.readFileSync(opts.fromSamples, 'utf8');
    const samples = JSON.parse(raw);
    const { report, jsonPath, mdPath } = writeReports(samples, opts.outDir);
    console.log(JSON.stringify({ mode: 'offline', overallStatus: report.overallStatus, jsonPath, mdPath }));
    if (report.overallStatus === 'FAIL') process.exitCode = 1;
    return;
  }

  if (process.platform !== 'win32') {
    console.error(
      `Live benchmark collection requires Windows (win32) with WebView2 and PowerShell Win32_Process.\n` +
      `Current platform: ${process.platform}.\n` +
      `Use --from-samples <json> to evaluate recorded samples and regenerate JSON/Markdown reports offline.`
    );
    process.exitCode = 1;
    return;
  }

  if (!opts.nativeExe || !opts.electronExe) {
    throw new Error('Both --native-exe and --electron-exe are required for live Windows collection');
  }

  const nativeDataDir =
    opts.nativeDataDir || path.join(path.dirname(opts.nativeExe), '.srv-data');

  const samples = {
    memoryMetric: 'PrivateUsage',
    meta: {
      platform: process.platform,
      arch: process.arch,
      timestamp: new Date().toISOString(),
      runs: opts.runs,
      settleMs: opts.settleMs,
      workspace: opts.workspace,
      nativeExe: opts.nativeExe,
      electronExe: opts.electronExe,
    },
    native: await measureSide('native', opts.nativeExe, opts.nativeDir, opts.nativeInstaller, nativeDataDir, opts),
    electron: await measureSide('electron', opts.electronExe, opts.electronDir, opts.electronInstaller, null, opts),
  };

  fs.mkdirSync(opts.outDir, { recursive: true });
  const samplesPath = path.join(opts.outDir, 'benchmark-samples.json');
  fs.writeFileSync(samplesPath, JSON.stringify(samples, null, 2) + '\n');

  const { report, jsonPath, mdPath } = writeReports(samples, opts.outDir);
  console.log(JSON.stringify({ mode: 'live', overallStatus: report.overallStatus, samplesPath, jsonPath, mdPath }));
  if (report.overallStatus === 'FAIL') process.exitCode = 1;
}

if (require.main === module) {
  main().catch((err) => {
    console.error(err.message || err);
    process.exitCode = 1;
  });
}

module.exports = {
  parseArgs,
  classifyProcessRole,
  getFileSizeBytes,
  getDirectorySizeBytes,
  readStartupPerf,
  writeReports,
};
