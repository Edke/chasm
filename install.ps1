# irm https://raw.githubusercontent.com/raine/chasm/main/install.ps1 | iex
# With a local copy, use .\install.ps1 -Uninstall to remove the programs.
param([switch]$Uninstall)

function Install-Chasm {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    if ($env:PROCESSOR_ARCHITECTURE -ne 'AMD64' -or [Environment]::OSVersion.Version.Build -lt 17763) {
        throw 'Chasm requires x64 Windows 10 1809 or later.'
    }
    $dir = if ($env:CHASM_INSTALL_DIR) { [IO.Path]::GetFullPath($env:CHASM_INSTALL_DIR) } else {
        Join-Path $env:LOCALAPPDATA 'Programs\Chasm'
    }
    $dir = $dir.TrimEnd('\')
    if ($dir.Contains(';')) { throw 'The installation path cannot contain a semicolon.' }
    $exe = Join-Path $dir 'chasm-app.exe'
    $shortcut = Join-Path ([Environment]::GetFolderPath('Programs')) 'Chasm.lnk'
    $shell = New-Object -ComObject WScript.Shell
    if ((Test-Path -LiteralPath $shortcut) -and $shell.CreateShortcut($shortcut).TargetPath -ne $exe) {
        throw "The shortcut $shortcut belongs to a different installation."
    }
    $marker = Join-Path $dir '.chasm-windows'
    $installed = Test-Path -LiteralPath $dir
    if ($installed) {
        $item = Get-Item -LiteralPath $dir -Force
        if (($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
            !(Test-Path -LiteralPath $marker -PathType Leaf) -or
            (Get-Content -Raw -LiteralPath $marker).Trim() -notmatch '^chasm-windows \d+\.\d+\.\d+$') {
            throw "Refusing to replace $dir, which isn't a Chasm installation."
        }
    }
    $files = @('chasm.exe','chasmd.exe','chasm-shim.exe','chasm-app.exe','LICENSE','THIRD_PARTY_LICENSES','.chasm-windows')
    if ($installed) {
        # A previous update may have left mapped binaries until their processes exited.
        foreach ($stage in (Get-ChildItem -LiteralPath $dir -Directory -Force -Filter '.chasm-stage-*')) {
            if ($stage.Attributes -band [IO.FileAttributes]::ReparsePoint) { continue }
            $owner = Join-Path $stage.FullName '.chasm-update-owner'
            if (!(Test-Path -LiteralPath $owner -PathType Leaf) -or
                (Get-Content -Raw -LiteralPath $owner).Trim() -ne "made by chasm's updater; safe to delete") { continue }
            foreach ($name in $files) {
                $oldFile = Join-Path $stage.FullName $name
                if (Test-Path -LiteralPath $oldFile -PathType Leaf) { Remove-Item -LiteralPath $oldFile -Force }
            }
            Remove-Item -LiteralPath $owner -Force
            if (!(Get-ChildItem -LiteralPath $stage.FullName -Force)) { [IO.Directory]::Delete($stage.FullName) }
        }
        $extra = Get-ChildItem -LiteralPath $dir -Force | Where-Object { $_.Name -notin ($files + '.chasm-install.lock') }
        if ($extra -and !$Uninstall) { throw "Unexpected files in $dir. Use chasm update instead." }
        foreach ($name in $files) {
            $path = Join-Path $dir $name
            if (Test-Path -LiteralPath $path -PathType Leaf) {
                try { [IO.File]::Open($path, 'Open', 'ReadWrite', 'None').Dispose() }
                catch { throw "Cannot replace $path. Quit Chasm and stop its sessions first." }
            }
        }
    }
    if ($Uninstall) {
        if (!$installed) { throw "No Chasm installation in $dir." }
        foreach ($name in $files + '.chasm-install.lock') {
            $file = Join-Path $dir $name
            if (Test-Path -LiteralPath $file -PathType Leaf) { Remove-Item -LiteralPath $file -Force }
        }
        if (!(Get-ChildItem -LiteralPath $dir -Force)) { [IO.Directory]::Delete($dir) }
        if (Test-Path -LiteralPath $shortcut) { Remove-Item -LiteralPath $shortcut }
    } else {
        $releases = 'https://github.com/raine/chasm/releases'
        $version = $env:CHASM_VERSION
        if (!$version) {
            $response = [Net.WebRequest]::Create("$releases/latest").GetResponse()
            try { $version = $response.ResponseUri.Segments[-1] -replace '^v','' }
            finally { $response.Close() }
        }
        if ($version -notmatch '^\d+\.\d+\.\d+$') { throw "Invalid release version $version" }
        $parent = Split-Path -Parent $dir
        [void][IO.Directory]::CreateDirectory($parent)
        $work = Join-Path $parent ".chasm-install-$([guid]::NewGuid())"
        [void][IO.Directory]::CreateDirectory($work)
        $previous = Join-Path $work 'previous'
        $published = $false
        try {
            $archive = "chasm-$version-windows-x86_64.tar.gz"
            foreach ($name in @($archive, "$archive.sha256")) {
                $out = Join-Path $work $name
                if ($env:CHASM_INSTALL_FROM) {
                    Copy-Item -LiteralPath (Join-Path $env:CHASM_INSTALL_FROM $name) -Destination $out
                } else {
                    Invoke-WebRequest -UseBasicParsing -Uri "$releases/download/v$version/$name" -OutFile $out
                }
            }
            $path = Join-Path $work $archive
            $expected = ((Get-Content -Raw -LiteralPath "$path.sha256") -split '\s+')[0]
            if ((Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash -ne $expected) {
                throw "Checksum mismatch for $archive."
            }
            & "$env:SystemRoot\System32\tar.exe" -xzf $path -C $work
            if ($LASTEXITCODE) { throw "Failed to extract $archive." }
            $tree = Join-Path $work 'chasm-windows'
            foreach ($name in $files) {
                if (!(Test-Path -LiteralPath (Join-Path $tree $name) -PathType Leaf)) { throw "Missing $name." }
            }
            if ((Get-Content -Raw -LiteralPath (Join-Path $tree '.chasm-windows')).Trim() -ne "chasm-windows $version") {
                throw "Unexpected version in $archive."
            }
            if ($installed) { [IO.Directory]::Move($dir, $previous) }
            try {
                [IO.Directory]::Move($tree, $dir)
                $published = $true
            }
            catch {
                if ($installed) { [IO.Directory]::Move($previous, $dir) }
                throw
            }
        } finally {
            if (!(Test-Path -LiteralPath $previous) -or $published) {
                Remove-Item -LiteralPath $work -Recurse -Force
            }
        }
        $link = $shell.CreateShortcut($shortcut)
        $link.TargetPath = $exe
        $link.WorkingDirectory = $env:USERPROFILE
        $link.Save()
    }

    $key = Get-Item 'HKCU:\Environment'
    $old = $key.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
    function Edit-Path([string]$value) {
        $entries = @($value -split ';' | Where-Object { $_.TrimEnd('\') -ne $dir })
        if ($Uninstall) { return $entries -join ';' }
        if ($entries.Count -ne ($value -split ';').Count) { return $value }
        if (!$value) { return $dir }
        return "$value;$dir"
    }
    $updated = Edit-Path $old
    if ($updated -cne $old) {
        Set-ItemProperty -LiteralPath 'HKCU:\Environment' -Name Path -Value $updated -Type ExpandString
        if (!('Chasm.Env' -as [type])) {
            Add-Type -Namespace Chasm -Name Env -MemberDefinition @'
[DllImport("user32.dll", CharSet = CharSet.Unicode)]
public static extern IntPtr SendMessageTimeout(IntPtr hWnd, uint Msg, UIntPtr wParam,
    string lParam, uint fuFlags, uint uTimeout, out UIntPtr lpdwResult);
'@
        }
        $result = [UIntPtr]::Zero
        [void][Chasm.Env]::SendMessageTimeout([IntPtr]0xffff, 0x1a, [UIntPtr]::Zero, 'Environment', 2, 5000, [ref]$result)
    }
    $env:Path = Edit-Path $env:Path
    if ($Uninstall) { Write-Host "Removed Chasm from $dir. Your data is unchanged." }
    else {
        Write-Host "Installed Chasm $version in $dir. Open Chasm from Start or run chasm in a new terminal."
        Write-Host "Tutorial: https://chasm.build/tutorial/"
    }
}

Install-Chasm
