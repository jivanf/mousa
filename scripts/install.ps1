[CmdletBinding()]
param(
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA 'Programs\Mousa'),
    [switch]$Launch,
    [switch]$RunTests,
    [switch]$SkipInteractiveTests,
    [switch]$WorkbenchOnly
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$root = Split-Path $PSScriptRoot -Parent
Push-Location $root
try {
    if ($WorkbenchOnly -and !$PSBoundParameters.ContainsKey('InstallDir')) {
        $InstallDir = Join-Path $env:LOCALAPPDATA 'Programs\Mousa\Workbench'
    }
    if ($env:PROCESSOR_ARCHITECTURE -ne 'AMD64') { throw 'This installer requires x64 Windows.' }
    $cargo = Get-Command cargo -ErrorAction SilentlyContinue
    if (!$cargo) {
        $env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
        $cargo = Get-Command cargo -ErrorAction Stop
    }
    $nativeTools = Get-Command dumpbin.exe -ErrorAction SilentlyContinue
    if ($nativeTools) {
        # Also support a configured x64 Developer PowerShell environment.
        $bin = Split-Path $nativeTools.Source -Parent
    } else {
        $vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
        if (!(Test-Path $vswhere)) { throw 'Install Visual Studio Build Tools with the Desktop development with C++ workload.' }
        $vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
        if (!$vs) { throw 'The Visual Studio C++ build tools are required.' }
        $msvc = Get-ChildItem "$vs\VC\Tools\MSVC" -Directory | Sort-Object Name -Descending | Select-Object -First 1
        $bin = Join-Path $msvc.FullName 'bin\Hostx64\x64'
    }
    $fxcPath = $env:GPUI_FXC_PATH
    if (!$fxcPath) {
        $fxc = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\*\x64\fxc.exe" -ErrorAction SilentlyContinue |
            Sort-Object FullName -Descending | Select-Object -First 1
        if ($fxc) { $fxcPath = $fxc.FullName }
    }
    if (!$fxcPath -or !(Test-Path $fxcPath)) { throw 'Install the Windows SDK, including its shader compiler (fxc.exe), or set GPUI_FXC_PATH.' }
    $deps = Join-Path $root 'target\windows-deps'
    New-Item -ItemType Directory -Force $deps | Out-Null
    function Get-VerifiedFile($Url, $Path, $Sha256) {
        if (!(Test-Path $Path) -or (Get-FileHash $Path -Algorithm SHA256).Hash -ne $Sha256) {
            & curl.exe --fail --location --silent --show-error $Url --output "$Path.download"
            if ($LASTEXITCODE -ne 0) { throw "Download failed: $Url" }
            if ((Get-FileHash "$Path.download" -Algorithm SHA256).Hash -ne $Sha256) { throw "Checksum mismatch: $Url" }
            Move-Item -LiteralPath "$Path.download" -Destination $Path -Force
        }
    }
    Get-VerifiedFile 'https://github.com/shinchiro/mpv-winbuild-cmake/releases/download/20261021/mpv-dev-x86_64-20261021-git-e471496c56.7z' "$deps\mpv.7z" 'efc719eff3dc5954b4a5efc800632808bcec01cc9034940dd14e5eb7fe9ea633'
    $sevenZip = Get-Command 7z.exe -ErrorAction SilentlyContinue
    if ($sevenZip) {
        & $sevenZip.Source x '-y' "-o$deps" "$deps\mpv.7z" | Out-Null
    } elseif (Test-Path "$env:ProgramFiles\7-Zip\7z.exe") {
        & "$env:ProgramFiles\7-Zip\7z.exe" x '-y' "-o$deps" "$deps\mpv.7z" | Out-Null
    } else {
        & tar -xf "$deps\mpv.7z" -C $deps
    }
    if ($LASTEXITCODE -ne 0) { throw 'Could not extract libmpv.' }
    # MSVC needs an import library; the upstream archive supplies a MinGW library.
    $exports = & "$bin\dumpbin.exe" /exports "$deps\libmpv-2.dll"
    if ($LASTEXITCODE -ne 0) { throw 'Could not read libmpv exports.' }
    $symbols = $exports | ForEach-Object { if ($_ -match '^\s+\d+\s+[0-9A-F]+\s+[0-9A-F]+\s+(mpv_\w+)') { $Matches[1] } }
    if (!$symbols) { throw 'No libmpv API exports found.' }
    @('LIBRARY libmpv-2.dll', 'EXPORTS') + $symbols | Set-Content "$deps\mpv.def" -Encoding ascii
    & "$bin\lib.exe" /nologo "/def:$deps\mpv.def" "/out:$deps\mpv.lib" /machine:x64
    if ($LASTEXITCODE -ne 0) { throw 'Could not create mpv.lib.' }
    # libmpv imports the Vulkan loader even when Mousa only plays audio. Ship it
    # beside the app rather than relying on a GPU driver to install it globally.
    Get-VerifiedFile 'https://sdk.lunarg.com/sdk/download/1.4.363.0/windows/vulkan-runtime-components.zip' "$deps\vulkan.zip" 'a25a927aa8b9f0371048f1861cf88ac3b9bc9b1fb332c42d897c8ab32695769a'
    Expand-Archive -LiteralPath "$deps\vulkan.zip" -DestinationPath "$deps\vulkan" -Force
    $vulkan = Join-Path $deps 'vulkan\VulkanRT-X64-1.4.363.0-Components'
    Copy-Item "$vulkan\x64\vulkan-1.dll", "$vulkan\VulkanRT-License.txt" -Destination $deps -Force
    Get-VerifiedFile 'https://github.com/yt-dlp/yt-dlp/releases/download/2026.12.12/yt-dlp.exe' "$deps\yt-dlp.exe" '4ecf269cf8d492df9a1e5c8b52658a2b531bb18cb7739045229707fa3d8c76b6'
    Get-VerifiedFile 'https://github.com/GyanD/codexffmpeg/releases/download/9.0.2/ffmpeg-9.0.2-essentials_build.zip' "$deps\ffmpeg.zip" '60f467265b1e312373dbcd92200c2618a74850f98d3d078e94296bb3fa2047ba'
    Expand-Archive -LiteralPath "$deps\ffmpeg.zip" -DestinationPath "$deps\ffmpeg" -Force
    $ffmpegDir = Join-Path $deps 'ffmpeg\ffmpeg-9.0.2-essentials_build'
    $ffmpeg = Join-Path $ffmpegDir 'bin\ffmpeg.exe'
    $ffmpegLicense = Join-Path $ffmpegDir 'LICENSE'
    if (!(Test-Path -LiteralPath $ffmpeg) -or !(Test-Path -LiteralPath $ffmpegLicense)) { throw 'Could not extract FFmpeg.' }
    Copy-Item -LiteralPath $ffmpeg -Destination "$deps\ffmpeg.exe" -Force
    Copy-Item -LiteralPath $ffmpegLicense -Destination "$deps\FFmpeg-License.txt" -Force
    if (!$WorkbenchOnly) {
        Get-VerifiedFile 'https://github.com/denoland/deno/releases/download/v2.9.10/deno-x86_64-pc-windows-msvc.zip' "$deps\deno.zip" 'a450f28de01bcad49005eb4a1963883e871c19a0a1f642292882e5d079f3482d'
        Get-VerifiedFile 'https://raw.githubusercontent.com/denoland/deno/v2.9.10/LICENSE.md' "$deps\Deno-License.txt" 'f62497fffecc0852960c8d3e6934b9db86d16396e9b604072e923892cae3a588'
        & tar -xf "$deps\deno.zip" -C $deps deno.exe
        if ($LASTEXITCODE -ne 0) { throw 'Could not extract Deno.' }
        & tar -czf "$deps\playback.tar.gz" -C $deps deno.exe Deno-License.txt
        if ($LASTEXITCODE -ne 0) { throw 'Could not package Deno.' }
    }
    $previousBundle = $env:MOUSA_PLAYBACK_BUNDLE
    $previousLib = $env:LIB
    $previousFxc = $env:GPUI_FXC_PATH
    $previousPath = $env:PATH
    try {
        $env:LIB = "$deps;$env:LIB"
        $env:GPUI_FXC_PATH = $fxcPath
        if ($WorkbenchOnly) {
            & $cargo.Source build --release --locked --example workbench
        } else {
            $env:MOUSA_PLAYBACK_BUNDLE = "$deps\playback.tar.gz"
            & $cargo.Source build --workspace --release --locked
        }
        if ($LASTEXITCODE -ne 0) { throw 'Mousa build failed.' }
        if ($RunTests) {
            $env:PATH = "$deps;$env:PATH"
            & $cargo.Source test --workspace --locked
            if ($LASTEXITCODE -ne 0) { throw 'Mousa tests failed.' }
            if (!$SkipInteractiveTests) {
                & $cargo.Source test --release --locked --test windows -- --ignored
                if ($LASTEXITCODE -ne 0) { throw 'Windows credential/playback smoke tests failed.' }
            }
        }
    } finally {
        $env:MOUSA_PLAYBACK_BUNDLE = $previousBundle
        $env:LIB = $previousLib
        $env:GPUI_FXC_PATH = $previousFxc
        $env:PATH = $previousPath
    }
    New-Item -ItemType Directory -Force $InstallDir | Out-Null
    if ($WorkbenchOnly) {
        $installed = Join-Path $InstallDir 'workbench.exe'
        Get-Process workbench -ErrorAction SilentlyContinue | Where-Object {
            $_.Path -eq $installed
        } | ForEach-Object {
            Stop-Process -Id $_.Id
            if (!$_.WaitForExit(10000)) { throw 'The running Workbench did not close.' }
        }
        Copy-Item 'target\release\examples\workbench.exe', "$deps\libmpv-2.dll", "$deps\vulkan-1.dll", "$deps\VulkanRT-License.txt" -Destination $InstallDir -Force
        if ((Get-FileHash $installed).Hash -ne (Get-FileHash 'target\release\examples\workbench.exe').Hash) { throw 'Installed Workbench does not match the build.' }
        $shell = New-Object -ComObject WScript.Shell
        $shortcut = $shell.CreateShortcut((Join-Path ([Environment]::GetFolderPath('Programs')) 'Mousa Workbench.lnk'))
        $shortcut.TargetPath = $installed
        $shortcut.WorkingDirectory = $InstallDir
        $shortcut.Description = 'Mousa UI workbench'
        $shortcut.IconLocation = "$installed,0"
        $shortcut.Save()
        Write-Host "Installed Mousa Workbench to $InstallDir."
        if ($Launch) { Start-Process -FilePath $installed -WorkingDirectory $InstallDir -WindowStyle Hidden }
        return
    }
    Copy-Item 'target\release\mousa.exe', 'target\release\mousa-mcp.exe', 'target\release\mousa-launcher.exe', "$deps\libmpv-2.dll", "$deps\yt-dlp.exe", "$deps\ffmpeg.exe", "$deps\FFmpeg-License.txt", "$deps\vulkan-1.dll", "$deps\VulkanRT-License.txt" -Destination $InstallDir -Force
    $installed = Join-Path $InstallDir 'mousa.exe'
    if ((Get-FileHash $installed).Hash -ne (Get-FileHash 'target\release\mousa.exe').Hash) { throw 'Installed executable does not match the build.' }
    $shell = New-Object -ComObject WScript.Shell
    $shortcut = $shell.CreateShortcut((Join-Path ([Environment]::GetFolderPath('Programs')) 'Mousa.lnk'))
    $launcher = Join-Path $InstallDir 'mousa-launcher.exe'
    $registration = Start-Process -FilePath $launcher -ArgumentList '--register' -Wait -PassThru
    if ($registration.ExitCode -ne 0) { throw 'Could not register the managed installation.' }
    $shortcut.TargetPath = $launcher
    $shortcut.WorkingDirectory = $InstallDir
    $shortcut.Description = 'Mousa music player'
    $shortcut.IconLocation = "$installed,0"
    $shortcut.Save()
    Write-Host "Installed Mousa to $InstallDir (Start menu: Mousa)."
    if ($Launch) { Start-Process -FilePath $launcher -WorkingDirectory $InstallDir }
} finally { Pop-Location }
