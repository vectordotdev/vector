# Build a temporary message resource for the native Event Log regression test.
# The caller supplies an isolated working directory and a unique provider name.
param([Parameter(Mandatory = $true)][string]$Provider)
$ErrorActionPreference = "Stop"

$sdk = Get-ItemPropertyValue 'HKLM:\SOFTWARE\Microsoft\Windows Kits\Installed Roots' KitsRoot10
$tools = Get-ChildItem (Join-Path $sdk 'bin') -Directory |
    Where-Object { Test-Path (Join-Path $_.FullName 'x64\mc.exe') } |
    Sort-Object Name -Descending | Select-Object -First 1
if (!$tools) { throw 'The Windows SDK message compiler is required' }
$bin = Join-Path $tools.FullName 'x64'

$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
$link = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 `
    -find 'VC\Tools\MSVC\**\bin\Hostx64\x64\link.exe' | Select-Object -First 1
if (!$link) { throw 'The MSVC linker is required' }

$manifest = Get-Content -Raw (Join-Path $PSScriptRoot 'metadata.man')
$manifest = $manifest.Replace('Vector-Metadata-Test', $Provider).Replace('PROVIDER-GUID', [guid]::NewGuid().ToString())
Set-Content -Path fixture.man -Value $manifest -Encoding UTF8
& (Join-Path $bin 'mc.exe') -um fixture.man
if ($LASTEXITCODE) { throw 'Message compilation failed' }
& (Join-Path $bin 'rc.exe') /nologo /fo fixture.res fixture.rc
if ($LASTEXITCODE) { throw 'Resource compilation failed' }
& $link /NOLOGO /DLL /NOENTRY /MACHINE:X64 /OUT:fixture.dll fixture.res
if ($LASTEXITCODE) { throw 'Resource linking failed' }

$dll = (Resolve-Path fixture.dll).Path
try {
    # Import can register the provider before channel activation fails.
    & wevtutil.exe im fixture.man "/rf:$dll" "/mf:$dll"
    if ($LASTEXITCODE) { throw 'Could not register test provider' }

    # On Windows Server, empty writes can succeed without producing a record.
    foreach ($id in 101, 102, 103, 101) {
        New-WinEvent -ProviderName $Provider -Id $id -Payload 'Native test'
    }
} catch {
    & wevtutil.exe um fixture.man
    if ($LASTEXITCODE) { throw "Could not unregister $Provider after setup failure: $_" }
    throw
}
