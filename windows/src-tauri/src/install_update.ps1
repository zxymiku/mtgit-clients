$ErrorActionPreference = 'Stop'
$update = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($settingsBase64)) | ConvertFrom-Json

function Install-VerifiedUpdate {
    param($update)

    $target = $update.target
    $backup = $target + '.old'
    $next = $target + '.' + [Guid]::NewGuid().ToString('N') + '.new'
    try {
        # Recheck the copy in the installation directory before replacing the executable.
        [IO.File]::Copy($update.staged, $next, $false)
        if ((Get-FileHash -LiteralPath $next -Algorithm SHA256).Hash -ine $update.expectedHash) {
            throw '更新文件校验失败。'
        }
        [IO.File]::Replace($next, $target, $backup, $false)
    } catch {
        if (-not [IO.File]::Exists($target) -and [IO.File]::Exists($backup)) {
            [IO.File]::Move($backup, $target)
        }
        throw
    } finally {
        Remove-Item -LiteralPath $next -Force -ErrorAction SilentlyContinue
    }
}

$worker = $null
$ready = $false
$appExited = $false
$installed = $false
$form = $null
$installDir = [IO.Path]::GetDirectoryName($update.target)
try {
    Add-Type -AssemblyName System.Windows.Forms
    $client = Get-Process -Id $update.appProcessId -ErrorAction SilentlyContinue
    if ($update.elevate) {
        # The elevated process only replaces files. This process restarts MTGit as the original user.
        $workerScript = @'
$ErrorActionPreference = 'Stop'
try {{
    $update = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{0}')) | ConvertFrom-Json
    $client = Get-Process -Id $update.appProcessId -ErrorAction SilentlyContinue
    if ($client -and -not $client.WaitForExit(60000)) {{ exit 2 }}
    & {{
{1}
    }} $update
    exit 0
}} catch {{
    exit 1
}}
'@ -f $settingsBase64, ${function:Install-VerifiedUpdate}.ToString()
        $encodedWorker = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($workerScript))
        try {
            $worker = Start-Process -FilePath $update.powershell -Verb RunAs -WindowStyle Hidden -PassThru `
                -WorkingDirectory ([IO.Path]::GetDirectoryName($update.powershell)) `
                -ArgumentList @('-NoProfile', '-NonInteractive', '-EncodedCommand', $encodedWorker)
        } catch {
            [Console]::WriteLine('DENIED')
            exit 1
        }
    }

    [Console]::WriteLine('READY')
    $ready = $true
    if ($client -and -not $client.WaitForExit(60000)) {
        throw 'MTGit 仍在运行，请退出并重新尝试更新。'
    }
    $appExited = $true

    $form = New-Object System.Windows.Forms.Form
    $form.Text = 'MTGit 更新'
    $form.ClientSize = [Drawing.Size]::new(360, 82)
    $form.StartPosition = 'CenterScreen'
    $form.FormBorderStyle = 'FixedDialog'
    $form.ControlBox = $false
    $label = New-Object System.Windows.Forms.Label
    $label.AutoSize = $true
    $label.Location = [Drawing.Point]::new(16, 16)
    $label.Text = '正在安装 MTGit 更新…'
    $bar = New-Object System.Windows.Forms.ProgressBar
    $bar.SetBounds(16, 46, 328, 12)
    $bar.Style = 'Marquee'
    $form.Controls.Add($label)
    $form.Controls.Add($bar)
    $form.Show()
    [Windows.Forms.Application]::DoEvents()

    if ($worker) {
        while (-not $worker.WaitForExit(100)) {
            [Windows.Forms.Application]::DoEvents()
        }
        if ($worker.ExitCode -ne 0) {
            throw "管理员更新程序无法替换客户端（退出代码 $($worker.ExitCode)）。"
        }
    } else {
        Install-VerifiedUpdate $update
    }
    $installed = $true
    $label.Text = '正在启动 MTGit…'
    [Windows.Forms.Application]::DoEvents()
    Start-Process -FilePath $update.target -WorkingDirectory $installDir
} catch {
    if (-not $ready) {
        [Console]::WriteLine('FAILED')
        exit 1
    }

    $detail = $_.Exception.Message
    $backup = $update.target + '.old'
    if ($installed) {
        $failed = $update.target + '.' + [Guid]::NewGuid().ToString('N') + '.new'
        try {
            [IO.File]::Replace($backup, $update.target, $failed, $false)
            $installed = $false
        } catch {
            $detail += "`n恢复旧版本失败。旧版本备份位于 $backup"
        } finally {
            Remove-Item -LiteralPath $failed -Force -ErrorAction SilentlyContinue
        }
    }
    if ($appExited -and -not $installed -and [IO.File]::Exists($update.target)) {
        try {
            Start-Process -FilePath $update.target -WorkingDirectory $installDir
        } catch {
            $detail += "`n无法重新打开 MTGit。"
        }
    }
    if ($form) { $form.Close() }
    [void][Windows.Forms.MessageBox]::Show("更新失败。`n$detail", 'MTGit 更新', 'OK', 'Error')
    exit 1
} finally {
    if ($form) { $form.Dispose() }
    Remove-Item -LiteralPath $update.staged -Force -ErrorAction SilentlyContinue
}
