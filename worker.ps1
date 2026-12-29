# Only the supervisor writes requests. Run supported pipelines in a fresh runspace.
using namespace System.Management.Automation
using namespace System.Management.Automation.Language
$ErrorActionPreference = 'Stop'
[Console]::InputEncoding = [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$env:PSModulePath = Join-Path $PSHOME 'Modules'
$allowed = @(
    'Get-Item','Get-ChildItem','Get-Content','Test-Path','Resolve-Path','Split-Path',
    'Join-Path','Get-Location','pwd','Get-Date','Get-FileHash','Get-Command','Get-Process',
    'Select-String','Select-Object','Sort-Object','Measure-Object','Group-Object',
    'Where-Object','Get-Unique','Write-Output','Start-Sleep','Out-String',
    'ConvertFrom-Json','ConvertTo-Json','ConvertFrom-Csv','ConvertTo-Csv','Format-Table','Format-List'
)
# Admit only the exact additional nodes belonging to a single literal
# property comparison. Nested commands and computed properties stay isolated.
function Test-PoolFilter([ScriptBlockExpressionAst]$Node, $Accepted) {
    $cmd = $Node.Parent
    if ($cmd -isnot [CommandAst] -or $cmd.GetCommandName() -ne 'Where-Object' -or
        $cmd.CommandElements.Count -ne 2 -or $cmd.Parent -isnot [PipelineAst] -or
        $cmd.Parent.PipelineElements[0] -eq $cmd) { return $false }
    $block = $Node.ScriptBlock
    if ($block.ParamBlock -or $block.BeginBlock -or $block.ProcessBlock -or $block.CleanBlock -or
        $block.DynamicParamBlock -or !$block.EndBlock.Unnamed -or $block.EndBlock.Traps.Count -or
        $block.EndBlock.Statements.Count -ne 1) { return $false }
    $statement = $block.EndBlock.Statements[0]
    if ($statement -isnot [PipelineAst] -or $statement.PipelineElements.Count -ne 1 -or
        $statement.PipelineElements[0] -isnot [CommandExpressionAst]) { return $false }
    $test = $statement.PipelineElements[0].Expression
    if ($test -isnot [BinaryExpressionAst] -or
        $test.Operator -notin @('Ieq','Ine','Ilt','Ile','Igt','Ige','Ceq','Cne','Clt','Cle','Cgt','Cge')) {
        return $false
    }
    $lhs = $test.Left
    if ($lhs.GetType() -ne [MemberExpressionAst] -or $lhs.Static -or
        $lhs.Expression -isnot [VariableExpressionAst] -or $lhs.Expression.Extent.Text -cne '$_' -or
        $lhs.Member -isnot [StringConstantExpressionAst] -or $lhs.Member.StringConstantType -ne 'BareWord' -or
        $lhs.Member.Extent.Text -cnotmatch '^[A-Za-z_][A-Za-z_0-9]*$') { return $false }
    $rhs = $test.Right
    if ($rhs -isnot [ConstantExpressionAst] -and !($rhs -is [VariableExpressionAst] -and
        $rhs.Extent.Text -in @('$true','$false','$null'))) { return $false }
    $null = $Accepted.Add($test)
    $null = $Accepted.Add($lhs.Expression)
    return $true
}
function Test-PoolPipeline([string]$Text) {
    $errors = $tokens = $null
    $tree = [Parser]::ParseInput($Text, [ref]$tokens, [ref]$errors)
    if ($errors.Count -or $tree.ScriptRequirements -or $tree.UsingStatements.Count) {return $false}
    $accepted = [Collections.Generic.HashSet[Ast]]::new()
    foreach ($node in $tree.FindAll({$true}, $true)) {
        if ($node -is [ScriptBlockExpressionAst]) {
            if (!(Test-PoolFilter $node $accepted)) {return $false}
        } elseif ($accepted.Contains($node)) {
            continue
        } elseif ($node -is [PipelineAst] -and $node.Background) {
            return $false
        } elseif ($node -is [CommandAst]) {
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
$maxChars = 8 * 1024 * 1024
$maxRows = 65536
function Limit-PoolText([string]$Text, [bool]$RowsCut) {
    $marker = "`n[... worker output truncated ...]`n"
    if ($RowsCut) { $Text += "`n[... worker row limit reached ...]`n" }
    if ($Text.Length -le $maxChars) {return $Text}
    $head = ($maxChars - $marker.Length) -shr 1
    $tail = $Text.Length - $head
    if ([char]::IsHighSurrogate($Text[$head - 1])) { $head-- }
    if ([char]::IsLowSurrogate($Text[$tail])) { $tail++ }
    return $Text.Substring(0, $head) + $marker + $Text.Substring($tail)
}
function New-PoolReply([int]$Code, [string]$Body, [string]$Err, [bool]$RowsCut) {
    $outCut = $RowsCut -or $Body.Length -gt $maxChars
    $errCut = $Err.Length -gt $maxChars
    return @{
        exit_code=$Code
        stdout=(Limit-PoolText $Body $RowsCut)
        stderr=(Limit-PoolText $Err $false)
        truncated=($outCut -or $errCut)
        upstream_truncated=($outCut -or $errCut)
        stdout_truncated=$outCut
        stderr_truncated=$errCut
        line_limit_reached=$RowsCut
    }
}
function Invoke-PoolRequest($Req) {
    if (!(Test-PoolPipeline $Req.command)) { return @{route='isolated'} }
    $pipe = [PowerShell]::Create()
    try {
        $pipe.Runspace.SessionStateProxy.Path.SetLocation([WildcardPattern]::Escape($Req.cwd)) | Out-Null
        $pipe.Runspace.SessionStateProxy.SetVariable('ErrorActionPreference','Stop')
        $pipe.Runspace.SessionStateProxy.SetVariable('ProgressPreference','SilentlyContinue')
        $null = $pipe.AddScript('$PSStyle.OutputRendering = "PlainText"').AddStatement()
        $null = $pipe.AddScript($Req.command).AddCommand('Out-String').AddParameter('Stream').AddParameter('Width',2048)
        $null = $pipe.AddCommand('Select-Object').AddParameter('First', ($maxRows + 1))
        $output = $pipe.Invoke()
        $rowsCut = $output.Count -gt $maxRows
        if ($rowsCut) { $output.RemoveAt($maxRows) }
        $body = [string]($output -join [Environment]::NewLine)
        if ($output.Count) { $body += [Environment]::NewLine }
        $err = [string]($pipe.Streams.Error -join [Environment]::NewLine)
        # Select-Object stops its upstream once enough rows have arrived.
        $failed = $pipe.Streams.Error.Count -gt 0 -or ($pipe.HadErrors -and !$rowsCut)
        return New-PoolReply ([int]$failed) $body $err $rowsCut
    } catch {
        return New-PoolReply 1 '' $_.Exception.Message $false
    } finally { $pipe.Dispose() }
}
[Console]::WriteLine('ready')
while ($null -ne ($line = [Console]::ReadLine())) {
    $req = $line | ConvertFrom-Json -DateKind String
    $reply = Invoke-PoolRequest $req
    [Console]::WriteLine(($reply | ConvertTo-Json -Compress -Depth 4))
}
