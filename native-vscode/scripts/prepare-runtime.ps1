# Prepare the VS Code runtime data root.
#
# Verifies that the vendored VS Code Server build matches runtime-manifest.json,
# installs the pinned Prettier VSIX through the official Server CLI and writes a
# stamp file so later runs can skip the work.
#
# Usage:
#   powershell.exe -NoProfile -ExecutionPolicy Bypass -File native-vscode/scripts/prepare-runtime.ps1
#
# Failures are fail-closed: the extension index and the stamp file are only
# written after a verified install, so a failed run leaves both untouched.
param(
  [string]$RuntimeRoot = (Split-Path -Parent $PSScriptRoot),
  [string]$DataRoot = $(if ($env:VSCODE_DATA) { $env:VSCODE_DATA } else { Join-Path (Split-Path -Parent $PSScriptRoot) '.srv-data' }),
  [string]$Manifest = (Join-Path $RuntimeRoot 'runtime-manifest.json')
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

function Fail([int]$Code, [string]$Message) {
  [Console]::Error.WriteLine($Message)
  exit $Code
}

function Read-JsonFile([string]$Path) {
  try {
    return ConvertFrom-Json -InputObject ([System.IO.File]::ReadAllText($Path))
  } catch {
    return $null
  }
}

# The Server writes the extension index either as one JSON object per line or as
# a single JSON array; accept both so the check does not depend on the build.
function Get-ExtensionRows([string]$Path) {
  $rows = New-Object System.Collections.ArrayList
  if (-not (Test-Path -LiteralPath $Path)) { return ,@() }
  $text = [System.IO.File]::ReadAllText($Path)
  if ([string]::IsNullOrWhiteSpace($text)) { return ,@() }
  foreach ($line in ($text -split '\r?\n')) {
    $trimmed = $line.Trim()
    if (-not $trimmed) { continue }
    $parsed = $null
    try { $parsed = ConvertFrom-Json -InputObject $trimmed } catch { continue }
    if ($parsed -is [System.Array]) {
      foreach ($item in $parsed) { [void]$rows.Add($item) }
    } else {
      [void]$rows.Add($parsed)
    }
  }
  if ($rows.Count -eq 0) {
    $whole = $null
    try { $whole = ConvertFrom-Json -InputObject $text } catch { $whole = $null }
    if ($null -ne $whole) {
      foreach ($item in @($whole)) { [void]$rows.Add($item) }
    }
  }
  return ,$rows.ToArray()
}

function Test-ExtensionInstalled($Rows, [string]$Id, [string]$Version) {
  foreach ($row in $Rows) {
    if ($null -eq $row) { continue }
    $identifier = $row.PSObject.Properties['identifier']
    if ($null -eq $identifier) { continue }
    if ([string]$identifier.Value.id -ne $Id) { continue }
    if ([string]$row.version -ne $Version) { continue }
    $metadata = $row.PSObject.Properties['metadata']
    if ($null -eq $metadata -or $null -eq $metadata.Value) { continue }
    if ([string]$metadata.Value.source -ne 'vsix') { continue }
    return $true
  }
  return $false
}

function Write-Stamp([string]$Path, $Upstream, $Prettier) {
  $stamp = [ordered]@{
    schema = 1
    upstream = [ordered]@{ version = [string]$Upstream.version; commit = [string]$Upstream.commit }
    prettier = [ordered]@{ id = [string]$Prettier.id; version = [string]$Prettier.version; sha256 = [string]$Prettier.sha256 }
    preparedAt = (Get-Date).ToUniversalTime().ToString('o')
  }
  $json = ConvertTo-Json -InputObject $stamp -Depth 6
  [System.IO.File]::WriteAllText($Path, $json + [Environment]::NewLine, (New-Object System.Text.UTF8Encoding($false)))
}

function Write-Summary([string]$Action, [string]$DataRoot, $Prettier) {
  $summary = [ordered]@{
    status = 'ok'
    action = $Action
    dataRoot = $DataRoot
    prettier = [ordered]@{ id = [string]$Prettier.id; version = [string]$Prettier.version }
  }
  Write-Output (ConvertTo-Json -InputObject $summary -Depth 4 -Compress)
}

# Get-FileHash only exists from PowerShell 4 on, and GitHub's Windows runners
# still ship a 3.0-era powershell.exe, so hash with .NET instead.
function Get-Sha256Hex([string]$Path) {
  $sha = [System.Security.Cryptography.SHA256]::Create()
  $stream = [System.IO.File]::OpenRead($Path)
  try {
    $bytes = $sha.ComputeHash($stream)
  } finally {
    $stream.Dispose()
    $sha.Dispose()
  }
  return ([System.BitConverter]::ToString($bytes)).Replace('-', '').ToLowerInvariant()
}

# Windows argument parsing leaves a stray quote behind when a quoted path
# ends with a backslash, so drop it before resolving the path.
function Resolve-FullPath([string]$Path) {
  return [System.IO.Path]::GetFullPath($Path.Trim().TrimEnd('"'))
}

$RuntimeRoot = Resolve-FullPath $RuntimeRoot
$DataRoot = Resolve-FullPath $DataRoot
$Manifest = Resolve-FullPath $Manifest

$serverRoot = Join-Path $RuntimeRoot 'vendor/vscode-server'
$nodeExe = Join-Path $serverRoot 'node.exe'
$serverMain = Join-Path $serverRoot 'out/server-main.js'
$productJson = Join-Path $serverRoot 'product.json'

$required = @(
  @{ path = $nodeExe; rel = 'vendor/vscode-server/node.exe' },
  @{ path = $serverMain; rel = 'vendor/vscode-server/out/server-main.js' },
  @{ path = $productJson; rel = 'vendor/vscode-server/product.json' }
)
$missing = @()
foreach ($item in $required) {
  if (-not (Test-Path -LiteralPath $item.path -PathType Leaf)) { $missing += $item.rel }
}
if ($missing.Count -gt 0) {
  Fail 2 ('runtime is incomplete: missing ' + ($missing -join ', '))
}

$manifestData = Read-JsonFile $Manifest
if ($null -eq $manifestData -or $null -eq $manifestData.upstream -or $null -eq $manifestData.prettier) {
  Fail 1 ('manifest is missing or invalid: ' + $Manifest)
}
$upstream = $manifestData.upstream
$prettier = $manifestData.prettier
if (-not $prettier.id -or -not $prettier.version -or -not $prettier.url -or -not $prettier.sha256) {
  Fail 1 ('manifest is missing or invalid: ' + $Manifest)
}

$product = Read-JsonFile $productJson
if ($null -eq $product) {
  Fail 3 ('runtime does not match manifest: cannot read ' + $productJson)
}
if ([string]$product.commit -ne [string]$upstream.commit -or [string]$product.version -ne [string]$upstream.version) {
  Fail 3 ('runtime does not match manifest: server commit=' + [string]$product.commit + ' version=' + [string]$product.version + ' expected commit=' + [string]$upstream.commit + ' version=' + [string]$upstream.version)
}

$rustHost = Join-Path $DataRoot 'rust-host'
$extensionsDir = Join-Path $rustHost 'extensions'
$serverDataDir = Join-Path $rustHost 'extension-server'
$prepareDir = Join-Path $rustHost '.prepare'
foreach ($dir in @($extensionsDir, $serverDataDir, $prepareDir)) {
  if (-not (Test-Path -LiteralPath $dir)) { New-Item -ItemType Directory -Path $dir -Force | Out-Null }
}

$lockPath = Join-Path $rustHost '.prepare.lock'
$lock = $null
try {
  $lock = [System.IO.File]::Open($lockPath, [System.IO.FileMode]::OpenOrCreate, [System.IO.FileAccess]::ReadWrite, [System.IO.FileShare]::None)
} catch {
  Fail 4 ('another prepare is already running: ' + $_.Exception.Message)
}

$extensionsIndex = Join-Path $extensionsDir 'extensions.json'
$stampPath = Join-Path $rustHost 'runtime-prepared.json'

try {
  $rows = Get-ExtensionRows $extensionsIndex
  if (Test-ExtensionInstalled $rows ([string]$prettier.id) ([string]$prettier.version)) {
    Write-Stamp $stampPath $upstream $prettier
    Write-Summary 'already-installed' $DataRoot $prettier
    exit 0
  }

  $vsixName = ([string]$prettier.id) + '-' + ([string]$prettier.version) + '.vsix'
  $partPath = Join-Path $prepareDir ($vsixName + '.part')
  $vsixPath = Join-Path $prepareDir $vsixName

  [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
  try {
    Invoke-WebRequest -UseBasicParsing -Uri ([string]$prettier.url) -OutFile $partPath
  } catch {
    if (Test-Path -LiteralPath $partPath) { Remove-Item -LiteralPath $partPath -Force -ErrorAction SilentlyContinue }
    Fail 5 ('download failed: ' + $_.Exception.Message)
  }

  $actualSize = (Get-Item -LiteralPath $partPath).Length
  $actualHash = Get-Sha256Hex $partPath
  $expectedHash = [string]$prettier.sha256
  if ($null -ne $prettier.size -and [int64]$prettier.size -ne [int64]$actualSize) {
    Remove-Item -LiteralPath $partPath -Force -ErrorAction SilentlyContinue
    Fail 6 ('SHA-256 mismatch: expected size ' + [string]$prettier.size + ' got ' + [string]$actualSize + ' (expected ' + $expectedHash + ' got ' + $actualHash + ')')
  }
  if ($expectedHash.ToLowerInvariant() -ne $actualHash.ToLowerInvariant()) {
    Remove-Item -LiteralPath $partPath -Force -ErrorAction SilentlyContinue
    Fail 6 ('SHA-256 mismatch: expected ' + $expectedHash + ' got ' + $actualHash)
  }

  if (Test-Path -LiteralPath $vsixPath) { Remove-Item -LiteralPath $vsixPath -Force -ErrorAction SilentlyContinue }
  Move-Item -LiteralPath $partPath -Destination $vsixPath -Force

  $previousPreference = $ErrorActionPreference
  $cliOutput = @()
  $cliExit = 0
  try {
    $ErrorActionPreference = 'Continue'
    $cliOutput = & $nodeExe $serverMain '--server-data-dir' $serverDataDir '--extensions-dir' $extensionsDir '--install-extension' $vsixPath 2>&1
    $cliExit = $LASTEXITCODE
  } finally {
    $ErrorActionPreference = $previousPreference
  }
  if ($cliExit -ne 0) {
    $cliText = (($cliOutput | ForEach-Object { $_.ToString() }) -join [Environment]::NewLine)
    Fail 7 ('extension install failed (exit ' + $cliExit + '): ' + $cliText)
  }

  $rows = Get-ExtensionRows $extensionsIndex
  if (-not (Test-ExtensionInstalled $rows ([string]$prettier.id) ([string]$prettier.version))) {
    Fail 8 ('extension index verification failed: ' + $extensionsIndex + ' has no vsix entry for ' + [string]$prettier.id + '@' + [string]$prettier.version)
  }

  Write-Stamp $stampPath $upstream $prettier
  Write-Summary 'installed' $DataRoot $prettier
  exit 0
} finally {
  if ($null -ne $lock) { $lock.Dispose(); $lock = $null }
}
