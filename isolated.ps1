$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Console]::InputEncoding = [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$OutputEncoding = [Console]::OutputEncoding
try {
    $request = [Console]::ReadLine() | ConvertFrom-Json -DateKind String
    Set-Location -LiteralPath $request.cwd
    [Environment]::CurrentDirectory = (Get-Location).ProviderPath
    $global:LASTEXITCODE = 0
    & ([scriptblock]::Create($request.command))
    if (!$?) { if ($LASTEXITCODE) {exit $LASTEXITCODE}; exit 1 }
    exit $LASTEXITCODE
} catch {
    [Console]::Error.WriteLine($_.Exception.Message)
    exit 1
}
