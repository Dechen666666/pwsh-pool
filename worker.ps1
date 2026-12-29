# Only the supervisor writes requests. Run supported pipelines in a fresh runspace.
using namespace System.Management.Automation
using namespace System.Management.Automation.Language
$ErrorActionPreference = 'Stop'
[Console]::InputEncoding = [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$env:PSModulePath = Join-Path $PSHOME 'Modules'
$allowed = @(
    'Get-Item','Get-ChildItem','Get-Content','Test-Path','Resolve-Path','Split-Path',
    'Join-Path','Get-Location','Get-Date','Get-FileHash','Get-Command','Get-Process',
    'Select-String','Select-Object','Sort-Object','Measure-Object','Group-Object',
    'Where-Object','Get-Unique','Write-Output','Start-Sleep','Out-String',
    'ConvertFrom-Json','ConvertTo-Json','ConvertFrom-Csv','ConvertTo-Csv','Format-Table','Format-List'
)
function Test-PoolPipeline([string]$Text) {
    $errors = $tokens = $null
    $tree = [Parser]::ParseInput($Text, [ref]$tokens, [ref]$errors)
    if ($errors.Count -or $tree.ScriptRequirements -or $tree.UsingStatements.Count) {return $false}
    foreach ($node in $tree.FindAll({$true}, $true)) {
        if ($node -is [CommandAst]) {
            if ($node.InvocationOperator -ne 'Unknown' -or $node.GetCommandName() -notin $allowed) {return $false}
        } elseif ($node -is [VariableExpressionAst]) {
            if ($node.VariablePath.UserPath -notin @('true','false','null','PWD','PID','PSVersionTable')) {return $false}
        } elseif ($node.GetType().Name -notin @(
            'ScriptBlockAst','NamedBlockAst','PipelineAst','CommandExpressionAst','CommandParameterAst',
            'StringConstantExpressionAst','ConstantExpressionAst','ArrayLiteralAst','ParenExpressionAst',
            'MemberExpressionAst','ExpandableStringExpressionAst','IndexExpressionAst'
        )) {return $false}
    }
    return $true
}
function Invoke-PoolRequest($Req) {
    if (!(Test-PoolPipeline $Req.command)) { return @{route='isolated'} }
    $pipe = [PowerShell]::Create()
    try {
        $pipe.Runspace.SessionStateProxy.Path.SetLocation([WildcardPattern]::Escape($Req.cwd)) | Out-Null
        $pipe.Runspace.SessionStateProxy.SetVariable('ErrorActionPreference','Stop')
        $pipe.Runspace.SessionStateProxy.SetVariable('ProgressPreference','SilentlyContinue')
        $null = $pipe.AddScript($Req.command).AddCommand('Select-Object').AddParameter('First',1025)
        $null = $pipe.AddCommand('Out-String').AddParameter('Width',2048)
        $output = $pipe.Invoke()
        $body = [string]($output -join [Environment]::NewLine)
        $err = [string]($pipe.Streams.Error -join [Environment]::NewLine)
        $cut = ($body.Length -gt 16000 -or $err.Length -gt 4000 -or $body.Split([char]10).Length -ge 1025)
        return @{ exit_code=[int]($pipe.HadErrors -or $err.Length -gt 0)
            stdout=$body.Substring(0,[Math]::Min(16000,$body.Length))
            stderr=$err.Substring(0,[Math]::Min(4000,$err.Length))
            truncated=$cut }
    } catch {
        $msg = $_.Exception.Message
        return @{exit_code=1; stdout=''; stderr=$msg.Substring(0,[Math]::Min(4000,$msg.Length)); truncated=$false}
    } finally { $pipe.Dispose() }
}
[Console]::WriteLine('ready')
while ($null -ne ($line = [Console]::ReadLine())) {
    $req = $line | ConvertFrom-Json -DateKind String
    $reply = Invoke-PoolRequest $req
    [Console]::WriteLine(($reply | ConvertTo-Json -Compress -Depth 4))
}
