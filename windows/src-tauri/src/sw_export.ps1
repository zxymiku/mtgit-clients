param(
  [Parameter(Mandatory = $true)][string]$SourcePath,
  [Parameter(Mandatory = $true)][string]$ResultPath,
  [string]$ManifestPath,
  [switch]$Probe
)

$ErrorActionPreference = 'Stop'
$report = [ordered]@{ ok = $false; swRevision = ''; usedActiveInstance = $false; globalError = ''; items = @() }
try {
  # Use the running installation first. Several SolidWorks versions can share the ProgID.
  $running = @(Get-Process -Name SLDWORKS -ErrorAction SilentlyContinue)
  $executables = @($running | ForEach-Object { $_.Path })
  $clsidKey = Get-Item 'Registry::HKEY_CLASSES_ROOT\SldWorks.Application\CLSID' -ErrorAction SilentlyContinue
  if ($clsidKey) {
    $serverKey = Get-Item ('Registry::HKEY_CLASSES_ROOT\CLSID\' + $clsidKey.GetValue('') + '\LocalServer32') -ErrorAction SilentlyContinue
    if ($serverKey -and $serverKey.GetValue('') -match '(?i)^\s*"?([^"]*?sldworks\.exe)(?:"|\s|$)') {
      $executables += [Environment]::ExpandEnvironmentVariables($Matches[1])
    }
  }
  $executables += (Join-Path $env:ProgramFiles 'SOLIDWORKS Corp\SOLIDWORKS\SLDWORKS.exe')
  $interop = $null
  foreach ($exe in ($executables | Where-Object { $_ } | Select-Object -Unique)) {
    if (-not [IO.File]::Exists($exe)) { continue }
    $candidate = Join-Path ([IO.Path]::GetDirectoryName($exe)) 'api\redist\SolidWorks.Interop.sldworks.dll'
    if ([IO.File]::Exists($candidate)) {
      $interop = $candidate
      break
    }
  }
  if (-not $interop) {
    throw '未找到本机 SolidWorks API 组件 SolidWorks.Interop.sldworks.dll。请在安装管理器中修复 SolidWorks 安装。'
  }

  [void][Reflection.Assembly]::LoadFrom($interop)
  Add-Type -Path $SourcePath -ReferencedAssemblies $interop
  $session = [Mtgit.SolidWorksSession]::new($running.Count -gt 0)
  try {
    $report.swRevision = $session.Revision
    $report.usedActiveInstance = $session.UsedActiveInstance
    if (-not $Probe) {
      $jobs = [IO.File]::ReadAllText($ManifestPath, [Text.Encoding]::UTF8) | ConvertFrom-Json
      $scratch = [IO.Path]::GetDirectoryName($ResultPath)
      $index = 0
      foreach ($job in $jobs) {
        $temporaryStep = Join-Path $scratch ('export-' + $index + '.step')
        $item = $session.Export([string]$job.src, [string]$job.dst, [int]$job.docType,
                                [string]$job.rel, [string]$job.snapshotRoot,
                                [bool]$job.selectedFilesOnly, $temporaryStep)
        $report.items += $item
        if ($item.bindingFailure) {
          $report.globalError = 'SolidWorks COM API 无法调用。请关闭 SolidWorks，使用安装管理器修复当前版本，然后重试。' + ' ' + $item.error
          break
        }
        $index++
      }
    }
    $report.ok = -not $report.globalError
  } finally {
    $session.Dispose()
  }
} catch {
  $report.globalError = $_.Exception.GetBaseException().Message
}
[IO.File]::WriteAllText($ResultPath, ($report | ConvertTo-Json -Depth 5 -Compress), (New-Object Text.UTF8Encoding($false)))
