param(
    [ValidateRange(1, 100)][int]$Runs = 3,
    [switch]$Large
)
$ErrorActionPreference = "Stop"
# Run from the workspace root. Build a separate copy so Cargo cannot reuse
# an executable compiled against the other version of neolog-core.
New-Item -ItemType Directory -Path target -Force | Out-Null
$root = Join-Path (Get-Location) "target\p1-c2dd991"
$zip = "$root.zip"
if (!(Test-Path -LiteralPath $root)) {
    git archive --format zip --output $zip c2dd991 Cargo.toml Cargo.lock crates
    if ($LASTEXITCODE) { throw "git archive failed" }
    Expand-Archive -LiteralPath $zip -DestinationPath $root
}
$dest = Join-Path $root 'crates\app\examples'
New-Item -ItemType Directory -Path "$dest\ordinary_p1" -Force | Out-Null
Copy-Item -LiteralPath crates\app\examples\ordinary_p1.rs -Destination $dest
Copy-Item -LiteralPath examples\p1_legacy.rs -Destination "$dest\ordinary_p1\ops.rs"
cargo build --release --offline --locked --manifest-path "$root\Cargo.toml" --target-dir "$root\target" -p neolog-app --example ordinary_p1
if ($LASTEXITCODE) { throw "baseline build failed" }
cargo build --release --offline --locked -p neolog-app --example ordinary_p1
if ($LASTEXITCODE) { throw "current build failed" }
$before = "$root\target\release\examples\ordinary_p1.exe"
$after = "target\release\examples\ordinary_p1.exe"
$cache = $env:NEOLOG_TEXT_CACHE
$rows = $env:P1_ROWS
try {
    $env:NEOLOG_TEXT_CACHE = "$root\cache"
    if ($Large) { $env:P1_ROWS = "10000000" }
    foreach ($run in 1..$Runs) {
        "Baseline $run"
        & "$PSScriptRoot\ordinary_perf.ps1" -Exe $before -Runs 1
        "P1 $run"
        & "$PSScriptRoot\ordinary_perf.ps1" -Exe $after -Runs 1
    }
} finally {
    $env:NEOLOG_TEXT_CACHE = $cache
    $env:P1_ROWS = $rows
}
