$ErrorActionPreference = "Stop"

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$Bin = Join-Path $RepoRoot "target\release\diffslice.exe"
if (-not (Test-Path $Bin)) {
    throw "Release binary not found at $Bin. Run `cargo build --release --locked` first."
}

function Invoke-Git {
    param([string]$Dir, [string[]]$GitArgs)
    Push-Location $Dir
    $prev = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        $out = & git @GitArgs 2>&1
        if ($LASTEXITCODE -ne 0) {
            throw "git $($GitArgs -join ' ') failed: $out"
        }
        return ($out | Out-String).Trim()
    } finally {
        $ErrorActionPreference = $prev
        Pop-Location
    }
}

function New-TempGitRepo {
    param([string]$Name)
    $dir = Join-Path ([System.IO.Path]::GetTempPath()) ("diffslice-bench-$Name-" + [System.Guid]::NewGuid().ToString("N").Substring(0, 8))
    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    Invoke-Git $dir @("init", "-b", "main") | Out-Null
    Invoke-Git $dir @("config", "core.autocrlf", "false") | Out-Null
    Invoke-Git $dir @("config", "user.name", "Benchmark Runner") | Out-Null
    Invoke-Git $dir @("config", "user.email", "bench@local.test") | Out-Null
    Invoke-Git $dir @("config", "commit.gpgsign", "false") | Out-Null
    return $dir
}

function Write-RepoFile {
    param([string]$Root, [string]$RelPath, [string]$Content)
    $full = Join-Path $Root $RelPath
    $parent = Split-Path -Parent $full
    if ($parent) { New-Item -ItemType Directory -Force -Path $parent | Out-Null }
    [System.IO.File]::WriteAllText($full, $Content, [System.Text.UTF8Encoding]::new($false))
}

$Results = @()

# ---------------------------------------------------------------------------
# Benchmark 1: Real-World Rust Dogfooding (diffslice v0.1.0..v0.2.0, warm cargo check)
# ---------------------------------------------------------------------------
Write-Host "[1/4] Running Rust Real-World Dogfood (diffslice v0.1.0..v0.2.0)..."
$swStatic = [System.Diagnostics.Stopwatch]::StartNew()
$staticRaw = & $Bin --repo $RepoRoot --json plan v0.1.0..v0.2.0 --no-verify --max-loc 800
$swStatic.Stop()
if ($LASTEXITCODE -ne 0) { throw "Rust static dogfood failed" }
$staticJson = $staticRaw | ConvertFrom-Json

$swRust = [System.Diagnostics.Stopwatch]::StartNew()
$rustRaw = & $Bin --repo $RepoRoot --json plan v0.1.0..v0.2.0 --max-loc 800
$swRust.Stop()
if ($LASTEXITCODE -ne 0) { throw "Rust live dogfood failed" }
$rustJson = $rustRaw | ConvertFrom-Json

$Results += [PSCustomObject]@{
    Scenario       = "Rust Real-World Dogfood (diffslice v0.1.0..v0.2.0)"
    Files          = $rustJson.total_files
    Units          = $rustJson.total_units
    Edges          = $rustJson.graph_edges
    StaticMs       = $swStatic.ElapsedMilliseconds
    TotalSlices    = $rustJson.report.slices.Count
    VerifiedSlices = @($rustJson.report.slices | Where-Object { $_.verified }).Count
    OracleRuns     = $rustJson.report.oracle_runs
    CacheHits      = $rustJson.report.oracle_cache_hits
    VerifiedMs     = $swRust.ElapsedMilliseconds
    Lossless       = $rustJson.report.lossless_verified
    Oracle         = ($rustJson.report.oracles_used -join ", ")
}

# ---------------------------------------------------------------------------
# Benchmark 2: TypeScript Monorepo (Workspace + Unchanged Barrel + ImportLedger + Node Oracle)
# ---------------------------------------------------------------------------
Write-Host "[2/4] Running TypeScript Monorepo + ImportLedger Benchmark..."
$tsRepo = New-TempGitRepo "ts-mono"
try {
    Write-RepoFile $tsRepo "package.json" '{"name":"acme-mono","private":true,"workspaces":["packages/*"]}'
    Write-RepoFile $tsRepo "packages/core/package.json" '{"name":"@acme/core","main":"./dist/index.js","types":"./dist/index.d.ts"}'
    Write-RepoFile $tsRepo "packages/core/src/index.ts" "export * from './tax';`nexport * from './currency';`n"
    Write-RepoFile $tsRepo "packages/core/src/currency.ts" "export const BASE_CCY = 'USD';`n"
    Write-RepoFile $tsRepo "packages/core/src/tax.ts" "export const BASE_TAX = 0.1;`n"
    $baseHub = "export const HUB_VER = 1;`n`n"
    for ($i = 1; $i -le 14; $i++) {
        $baseHub += "export function keepFn$i(x: number) { return x + $i; }`n"
    }
    Write-RepoFile $tsRepo "packages/app/package.json" '{"name":"@acme/app"}'
    Write-RepoFile $tsRepo "packages/app/src/hub.ts" $baseHub
    Write-RepoFile $tsRepo "check_ts_imports.mjs" @'
import fs from "node:fs";
import path from "node:path";

function walk(dir, acc = []) {
  if (!fs.existsSync(dir)) return acc;
  for (const ent of fs.readdirSync(dir, { withFileTypes: true })) {
    const p = path.join(dir, ent.name);
    if (ent.isDirectory()) walk(p, acc);
    else if (p.endsWith(".ts")) acc.push(p);
  }
  return acc;
}

const files = walk("packages");
const allCode = new Map(files.map(f => [f.replace(/\\/g, "/"), fs.readFileSync(f, "utf8")]));
let errors = 0;
for (const [f, src] of allCode.entries()) {
  const re = /import\s+\{([^}]+)\}\s+from\s+["']([^"']+)["']/g;
  for (const m of src.matchAll(re)) {
    const syms = m[1].split(",").map(s => s.trim()).filter(Boolean);
    const spec = m[2];
    let targetCode = "";
    if (spec === "@acme/core") {
      targetCode = (allCode.get("packages/core/src/tax.ts") || "") + "\n" + (allCode.get("packages/core/src/currency.ts") || "");
    } else if (spec.startsWith(".")) {
      const resolved = path.posix.normalize(path.posix.join(path.posix.dirname(f), spec)) + ".ts";
      targetCode = allCode.get(resolved) || "";
      if (!targetCode) {
        console.error(`${f}(1,1): error TS2307: Cannot find module '${spec}'`);
        errors++;
        continue;
      }
    }
    for (const sym of syms) {
      if (!targetCode.includes(sym)) {
        console.error(`${f}(1,1): error TS2305: Module '"${spec}"' has no exported member '${sym}'`);
        errors++;
      }
    }
  }
}
process.exit(errors > 0 ? 1 : 0);
'@
    Invoke-Git $tsRepo @("add", "-A") | Out-Null
    Invoke-Git $tsRepo @("commit", "-m", "base monorepo") | Out-Null
    Invoke-Git $tsRepo @("checkout", "-b", "feat/monorepo-billing") | Out-Null

    Write-RepoFile $tsRepo "packages/core/src/types.ts" "export interface Invoice { id: string; subtotal: number; currency: string; }`nexport interface Receipt { invoiceId: string; total: number; }`n"
    Write-RepoFile $tsRepo "packages/core/src/currency.ts" "export const BASE_CCY = 'USD';`nexport function formatMoney(cents: number, ccy: string) { return `${ccy} ${(cents / 100).toFixed(2)}`; }`n"
    Write-RepoFile $tsRepo "packages/core/src/tax.ts" "import { Invoice } from './types';`nexport const BASE_TAX = 0.1;`nexport function computeTax(inv: Invoice) { return Math.round(inv.subtotal * 0.2); }`n"
    Write-RepoFile $tsRepo "packages/app/src/alpha.ts" "export function runAlphaStep(n: number) { return n * 2; }`n"
    Write-RepoFile $tsRepo "packages/app/src/beta.ts" "export function runBetaStep(n: number) { return n * 3; }`n"

    $newHub = "import { runAlphaStep } from './alpha';`nimport { runBetaStep } from './beta';`n`nexport const HUB_VER = 1;`n`nexport function executeAlpha(v: number) {`n  return runAlphaStep(v) + 1;`n}`n`n"
    for ($i = 1; $i -le 14; $i++) {
        $newHub += "export function keepFn$i(x: number) { return x + $i; }`n"
    }
    $newHub += "`nexport function executeBeta(v: number) {`n  return runBetaStep(v) + 2;`n}`n"
    Write-RepoFile $tsRepo "packages/app/src/hub.ts" $newHub
    Write-RepoFile $tsRepo "packages/app/src/api/billing_route.ts" "import { computeTax, formatMoney } from '@acme/core';`nimport { executeAlpha, executeBeta } from '../hub';`nexport function handleBilling(subtotal: number) {`n  const tax = computeTax({ id: '1', subtotal, currency: 'USD' });`n  return formatMoney(executeAlpha(subtotal) + executeBeta(tax), 'USD');`n}`n"
    Write-RepoFile $tsRepo "packages/app/tests/billing_route.test.ts" "import { handleBilling } from '../src/api/billing_route';`nexport const smoke = handleBilling(1000);`n"
    Write-RepoFile $tsRepo "README.md" "# Billing Architecture`n"
    Invoke-Git $tsRepo @("add", "-A") | Out-Null
    Invoke-Git $tsRepo @("commit", "-m", "monorepo mega feature") | Out-Null

    $swTsStatic = [System.Diagnostics.Stopwatch]::StartNew()
    & $Bin --repo $tsRepo --json plan main..HEAD --no-verify --max-loc 12 | Out-Null
    $swTsStatic.Stop()
    if ($LASTEXITCODE -ne 0) { throw "ts static benchmark failed" }

    $swTs = [System.Diagnostics.Stopwatch]::StartNew()
    $tsRaw = & $Bin --repo $tsRepo --json plan main..HEAD --max-loc 12 --verify-cmd "node check_ts_imports.mjs"
    if ($LASTEXITCODE -ne 0) { throw "TS benchmark failed" }
    $swTs.Stop()
    $tsJson = $tsRaw | ConvertFrom-Json

    $Results += [PSCustomObject]@{
        Scenario       = "Synthetic TS Monorepo (Workspace + Barrel + ImportLedger)"
        Files          = $tsJson.total_files
        Units          = $tsJson.total_units
        Edges          = $tsJson.graph_edges
        StaticMs       = $swTsStatic.ElapsedMilliseconds
        TotalSlices    = $tsJson.report.slices.Count
        VerifiedSlices = @($tsJson.report.slices | Where-Object { $_.verified }).Count
        OracleRuns     = $tsJson.report.oracle_runs
        CacheHits      = $tsJson.report.oracle_cache_hits
        VerifiedMs     = $swTs.ElapsedMilliseconds
        Lossless       = $tsJson.report.lossless_verified
        Oracle         = "node AST/import verifier"
    }
} finally {
    Remove-Item -Recurse -Force $tsRepo -ErrorAction SilentlyContinue
}

# ---------------------------------------------------------------------------
# Benchmark 3: Python Backend (Alembic Chain + ImportLedger + Live Python Import Verifier)
# ---------------------------------------------------------------------------
Write-Host "[3/4] Running Python Backend + Alembic + ImportLedger Benchmark..."
$pyRepo = New-TempGitRepo "py-backend"
try {
    Write-RepoFile $pyRepo "app/__init__.py" ""
    Write-RepoFile $pyRepo "app/models/__init__.py" ""
    Write-RepoFile $pyRepo "app/services/__init__.py" ""
    Write-RepoFile $pyRepo "app/api/__init__.py" ""
    Write-RepoFile $pyRepo "app/services/helper_a.py" "def helper_a(x: int) -> int:`n    return x + 1`n"
    Write-RepoFile $pyRepo "app/services/helper_b.py" "def helper_b(x: int) -> int:`n    return x + 2`n"
    $basePySvc = "SERVICE_VER = 1`n`n"
    for ($i = 1; $i -le 12; $i++) {
        $basePySvc += "def stable_$i(v: int) -> int:`n    return v + $i`n`n"
    }
    Write-RepoFile $pyRepo "app/services/engine.py" $basePySvc
    Write-RepoFile $pyRepo "verify_py.py" @'
import ast, importlib, pathlib, sys

root = pathlib.Path(".")
# 1. Verify Alembic revision chain integrity
revs = {}
downs = {}
for p in sorted(root.glob("alembic/versions/*.py")):
    tree = ast.parse(p.read_text(encoding="utf-8"), str(p))
    rev = down = None
    for node in tree.body:
        if isinstance(node, ast.Assign) and len(node.targets) == 1 and isinstance(node.targets[0], ast.Name):
            if node.targets[0].id == "revision" and isinstance(node.value, ast.Constant):
                rev = node.value.value
            elif node.targets[0].id == "down_revision" and isinstance(node.value, ast.Constant):
                down = node.value.value
    if rev:
        revs[rev] = str(p)
        downs[rev] = down
for rev, down in downs.items():
    if down is not None and down not in revs:
        print(f"{revs[rev]}:1:1: error[migration] Missing down_revision `{down}`", file=sys.stderr)
        sys.exit(1)

# 2. Import every Python module under app/ to validate imports and definitions
sys.path.insert(0, str(root.resolve()))
for p in sorted(root.glob("app/**/*.py")):
    if p.name == "__init__.py":
        continue
    mod = ".".join(p.with_suffix("").parts)
    importlib.import_module(mod)
'@
    Invoke-Git $pyRepo @("add", "-A") | Out-Null
    Invoke-Git $pyRepo @("commit", "-m", "base python backend") | Out-Null
    Invoke-Git $pyRepo @("checkout", "-b", "feat/py-billing") | Out-Null

    Write-RepoFile $pyRepo "alembic/versions/a1b2c3_create_ledger.py" "revision = 'a1b2c3'`ndown_revision = None`ndef upgrade():`n    pass`n"
    Write-RepoFile $pyRepo "alembic/versions/09f8e7_add_tax_col.py" "revision = '09f8e7'`ndown_revision = 'a1b2c3'`ndef upgrade():`n    pass`n"
    Write-RepoFile $pyRepo "app/models/invoice.py" "from dataclasses import dataclass`n`n@dataclass`nclass Invoice:`n    subtotal: int`n    rate: float = 0.2`n"
    $newPySvc = "from app.services.helper_a import helper_a`nfrom app.services.helper_b import helper_b`n`nSERVICE_VER = 1`n`ndef run_part_a(v: int) -> int:`n    return helper_a(v) * 2`n`n"
    for ($i = 1; $i -le 12; $i++) {
        $newPySvc += "def stable_$i(v: int) -> int:`n    return v + $i`n`n"
    }
    $newPySvc += "def run_part_b(v: int) -> int:`n    return helper_b(v) * 3`n"
    Write-RepoFile $pyRepo "app/services/engine.py" $newPySvc
    Write-RepoFile $pyRepo "app/api/routes.py" "from app.models.invoice import Invoice`nfrom app.services.engine import run_part_a, run_part_b`n`ndef price_invoice(subtotal: int) -> int:`n    inv = Invoice(subtotal=subtotal)`n    return run_part_a(inv.subtotal) + run_part_b(inv.subtotal)`n"
    Write-RepoFile $pyRepo "tests/test_routes.py" "from app.api.routes import price_invoice`n`ndef test_price():`n    assert price_invoice(10) > 0`n"
    Write-RepoFile $pyRepo "docs/billing.md" "# Python Billing Service`n"
    Invoke-Git $pyRepo @("add", "-A") | Out-Null
    Invoke-Git $pyRepo @("commit", "-m", "add alembic + models + split engine + routes") | Out-Null

    $swPyStatic = [System.Diagnostics.Stopwatch]::StartNew()
    & $Bin --repo $pyRepo --json plan main..HEAD --no-verify --max-loc 8 | Out-Null
    $swPyStatic.Stop()
    if ($LASTEXITCODE -ne 0) { throw "py static benchmark failed" }

    $swPy = [System.Diagnostics.Stopwatch]::StartNew()
    $pyRaw = & $Bin --repo $pyRepo --json plan main..HEAD --max-loc 8 --verify-cmd "py verify_py.py"
    if ($LASTEXITCODE -ne 0) { throw "Python benchmark failed" }
    $swPy.Stop()
    $pyJson = $pyRaw | ConvertFrom-Json

    $Results += [PSCustomObject]@{
        Scenario       = "Synthetic Python Backend (Alembic + ImportLedger + Live Import Check)"
        Files          = $pyJson.total_files
        Units          = $pyJson.total_units
        Edges          = $pyJson.graph_edges
        StaticMs       = $swPyStatic.ElapsedMilliseconds
        TotalSlices    = $pyJson.report.slices.Count
        VerifiedSlices = @($pyJson.report.slices | Where-Object { $_.verified }).Count
        OracleRuns     = $pyJson.report.oracle_runs
        CacheHits      = $pyJson.report.oracle_cache_hits
        VerifiedMs     = $swPy.ElapsedMilliseconds
        Lossless       = $pyJson.report.lossless_verified
        Oracle         = "py verify_py.py (Alembic + importlib)"
    }
} finally {
    Remove-Item -Recurse -Force $pyRepo -ErrorAction SilentlyContinue
}

# ---------------------------------------------------------------------------
# Benchmark 4: Polyglot Scoped Oracle Cache & Parallel Execution (--jobs 4)
# ---------------------------------------------------------------------------
Write-Host "[4/4] Running Polyglot Scoped Oracle Cache Benchmark..."
$polyRepo = New-TempGitRepo "polyglot-cache"
try {
    Write-RepoFile $polyRepo ".diffslice.toml" @'
[[oracles]]
name = "ts-oracle"
cmd = "node -e \"setTimeout(() => process.exit(0), 60)\""
languages = ["ts"]

[[oracles]]
name = "py-oracle"
cmd = "node -e \"setTimeout(() => process.exit(0), 60)\""
languages = ["py"]

[[oracles]]
name = "go-oracle"
cmd = "node -e \"setTimeout(() => process.exit(0), 60)\""
languages = ["go"]
'@
    Write-RepoFile $polyRepo "go.mod" "module acme.dev/poly`n`ngo 1.24`n"
    Write-RepoFile $polyRepo "README.md" "# Polyglot`n"
    Invoke-Git $polyRepo @("add", "-A") | Out-Null
    Invoke-Git $polyRepo @("commit", "-m", "base polyglot") | Out-Null
    Invoke-Git $polyRepo @("checkout", "-b", "feat/poly") | Out-Null

    Write-RepoFile $polyRepo "web/types/dto.ts" "export interface Dto { id: string; }`n"
    Write-RepoFile $polyRepo "web/core/client.ts" "import { Dto } from '../types/dto';`nexport const send = (d: Dto) => d.id;`n"
    Write-RepoFile $polyRepo "svc/models/rec.py" "class Rec:`n    id: int = 1`n"
    Write-RepoFile $polyRepo "svc/api/views.py" "from svc.models.rec import Rec`ndef get_rec(): return Rec()`n"
    Write-RepoFile $polyRepo "internal/tax/calc.go" "package tax`nfunc Calc(v int) int { return v * 2 }`n"
    Write-RepoFile $polyRepo "cmd/worker/main.go" "package main`nimport `"acme.dev/poly/internal/tax`"`nfunc main() { _ = tax.Calc(5) }`n"
    Write-RepoFile $polyRepo "docs/arch.md" "# Architecture`n"
    Write-RepoFile $polyRepo "README.md" "# Polyglot`nUpdated.`n"
    Invoke-Git $polyRepo @("add", "-A") | Out-Null
    Invoke-Git $polyRepo @("commit", "-m", "polyglot stack") | Out-Null

    $swPolyStatic = [System.Diagnostics.Stopwatch]::StartNew()
    & $Bin --repo $polyRepo --json plan main..HEAD --no-verify --max-loc 4 | Out-Null
    $swPolyStatic.Stop()
    if ($LASTEXITCODE -ne 0) { throw "poly static benchmark failed" }

    $swPoly = [System.Diagnostics.Stopwatch]::StartNew()
    $polyRaw = & $Bin --repo $polyRepo --json plan main..HEAD --max-loc 4 --jobs 4
    if ($LASTEXITCODE -ne 0) { throw "Polyglot benchmark failed" }
    $swPoly.Stop()
    $polyJson = $polyRaw | ConvertFrom-Json

    $Results += [PSCustomObject]@{
        Scenario       = "Simulated Polyglot Monorepo (TS + Py + Go + Docs, 3 Scoped Oracles)"
        Files          = $polyJson.total_files
        Units          = $polyJson.total_units
        Edges          = $polyJson.graph_edges
        StaticMs       = $swPolyStatic.ElapsedMilliseconds
        TotalSlices    = $polyJson.report.slices.Count
        VerifiedSlices = @($polyJson.report.slices | Where-Object { $_.verified }).Count
        OracleRuns     = $polyJson.report.oracle_runs
        CacheHits      = $polyJson.report.oracle_cache_hits
        VerifiedMs     = $swPoly.ElapsedMilliseconds
        Lossless       = $polyJson.report.lossless_verified
        Oracle         = "3 scoped oracles (--jobs 4)"
    }
} finally {
    Remove-Item -Recurse -Force $polyRepo -ErrorAction SilentlyContinue
}

Write-Host "`n=== BENCHMARK SUMMARY ==="
$Results | Format-Table -AutoSize
$Results | ConvertTo-Json -Depth 4
