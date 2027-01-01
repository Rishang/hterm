# Installs or updates hterm from its GitHub releases, in PowerShell:
#   irm https://raw.githubusercontent.com/Rishang/hterm/main/install.ps1 | iex
#
# $env:HTERM_VERSION      release tag to install, such as 4.5 (default: the latest)
# $env:HTERM_INSTALL_DIR  where to put it (default: %LOCALAPPDATA%\Programs\hterm)

# A function, so that nothing leaks into the session that runs it. It throws
# instead of calling exit, which would close that window.
function Install-Hterm {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue' # the progress bar makes Windows PowerShell download very slowly
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    # The second variable is set only in a 32-bit PowerShell, and names the real processor.
    $arch = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
    $target = switch ($arch) {
        'AMD64' { 'x86_64-pc-windows-msvc' }
        'ARM64' { 'aarch64-pc-windows-msvc' }
        default { throw "hterm install: no Windows binary for '$arch'" }
    }

    $release = if ($env:HTERM_VERSION -and $env:HTERM_VERSION -ne 'latest') { "download/$env:HTERM_VERSION" } else { 'latest/download' }
    $url = "https://github.com/Rishang/hterm/releases/$release/hterm-$target.exe"
    $dir = if ($env:HTERM_INSTALL_DIR) { $env:HTERM_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\hterm' }
    $dir = (New-Item -ItemType Directory -Force -Path $dir).FullName
    $exe = Join-Path $dir 'hterm.exe'
    $new = Join-Path $dir 'hterm.new.exe'
    $old = Join-Path $dir 'hterm.old.exe'

    try {
        Write-Host "Downloading $url"
        try { Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile $new }
        catch { throw "hterm install: download failed: $($_.Exception.Message)" }
        $version = & $new --version
        if ($LASTEXITCODE -ne 0) { throw "hterm install: the downloaded program doesn't run here. Nothing was changed." }

        # Windows can't overwrite a running program, but it can rename it.
        if (Test-Path -LiteralPath $old) { Remove-Item -Force -LiteralPath $old -ErrorAction SilentlyContinue }
        if (Test-Path -LiteralPath $old) { throw "hterm install: an older hterm is still running. Stop it and try again." }
        if (Test-Path -LiteralPath $exe) { Move-Item -LiteralPath $exe -Destination $old }
        try { Move-Item -LiteralPath $new -Destination $exe }
        catch {
            if (Test-Path -LiteralPath $old) { Move-Item -LiteralPath $old -Destination $exe }
            throw
        }
        # Fails while the old version is running: the next update removes it.
        Remove-Item -Force -LiteralPath $old -ErrorAction SilentlyContinue
    }
    finally {
        Remove-Item -Force -LiteralPath $new -ErrorAction SilentlyContinue
    }
    Write-Host "Installed $version to $exe"

    # Read unexpanded, so that entries such as %USERPROFILE%\bin stay as they are.
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
    try {
        $userPath = [string]$key.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
        if (($userPath -split ';') -notcontains $dir) {
            $key.SetValue('Path', (@($userPath.TrimEnd(';'), $dir) -ne '' -join ';'), 'ExpandString')
            # Changing any variable this way tells running programs to reload them all.
            [Environment]::SetEnvironmentVariable('HTERM_PATH_CHANGED', '1', 'User')
            [Environment]::SetEnvironmentVariable('HTERM_PATH_CHANGED', [NullString]::Value, 'User')
            Write-Host "Added $dir to your PATH. Terminals that are already open need a restart."
        }
    }
    finally { $key.Dispose() }
    if (($env:Path -split ';') -notcontains $dir) { $env:Path = "$env:Path;$dir" }
}

Install-Hterm
