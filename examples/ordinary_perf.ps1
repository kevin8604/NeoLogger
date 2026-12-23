param(
    [string]$Exe = "target/release/examples/ordinary_perf.exe",
    [ValidateRange(1, 1000)][int]$Runs = 3
)
$ErrorActionPreference = "Stop"

foreach ($run in 1..$Runs) {
    "Run $run"
    $info = [System.Diagnostics.ProcessStartInfo]::new()
    $info.FileName = (Resolve-Path -LiteralPath $Exe).Path
    $info.Arguments = "--handshake"
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardInput = $true
    $process = [System.Diagnostics.Process]::Start($info)
    try {
        # The benchmark waits after each timed stage so memory is sampled
        # before the next operation starts, outside the measured interval.
        while ($null -ne ($line = $process.StandardOutput.ReadLine())) {
            $process.Refresh()
            $privateMiB = [Math]::Round($process.PrivateMemorySize64 / 1MB, 1)
            $ws = [Math]::Round($process.WorkingSet64 / 1MB, 1)
            $peak = [Math]::Round($process.PeakWorkingSet64 / 1MB, 1)
            "$line   PrivateMiB=$privateMiB WS_MiB=$ws PeakWS_MiB=$peak"
            $process.StandardInput.WriteLine('')
        }
        $process.WaitForExit()
        if ($process.ExitCode -ne 0) { throw "Benchmark failed ($($process.ExitCode))" }
    } finally {
        $process.StandardInput.Close()
        $process.Dispose()
    }
}
