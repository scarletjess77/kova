#Requires -Version 7.0
[CmdletBinding(DefaultParameterSetName = 'Preflight')]
param(
    [Parameter(Mandatory)][string]$CandidateInstaller,
    [Parameter(Mandatory, ParameterSetName = 'Preflight', HelpMessage = 'The executable packaged inside the NSIS installer.')]
    [string]$CandidateApp,
    [Parameter(Mandatory, ParameterSetName = 'Draft')]
    [ValidatePattern('\A[0-9a-fA-F]{64}\z')][string]$DraftInstallerSha256,
    [Parameter(Mandatory, ParameterSetName = 'Preflight')]
    [Parameter(ParameterSetName = 'Draft')][string]$StagedCores
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if (-not $IsWindows -or $env:GITHUB_ACTIONS -ne 'true' -or
    $env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or $env:RUNNER_ARCH -ne 'X64' -or
    $env:GITHUB_REF -ne 'refs/heads/qa/v0.4.1-windows') {
    throw 'Run this smoke test only on the hosted Windows x64 QA branch runner.'
}
$principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'The installer smoke test needs administrator access on the runner.'
}

$started = Get-Date
$temp = Join-Path $env:RUNNER_TEMP 'kova-installer-smoke'
$installDir = Join-Path $env:ProgramFiles 'Kova'
$serviceDir = Join-Path $env:ProgramFiles 'Kova Service'
$serviceCoreDir = Join-Path $serviceDir 'cores'
$appExe = Join-Path $installDir 'kova.exe'
$uninstaller = Join-Path $installDir 'uninstall.exe'
$serviceExe = Join-Path $serviceDir 'kova-service.exe'
$dataDir = Join-Path $env:APPDATA 'app.kova.client'
$uninstallKeys = @(
    'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Kova'
    'HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\Kova'
)
$markerName = 'KovaInstallerSmoke'
$marker = [guid]::NewGuid().ToString()
$draftMode = $PSCmdlet.ParameterSetName -eq 'Draft'
$mode = if ($draftMode) { 'Exact release draft installer smoke' } else { 'Unsigned pre-tag smoke preflight' }
$phase = 'preflight'
$checks = [Collections.Generic.List[string]]::new()
$requiredCores = @('mihomo.exe', 'xray.exe', 'geoip.dat', 'geosite.dat')
$coreHashes = [ordered]@{}

function Get-UninstallEntry {
    foreach ($key in $uninstallKeys) {
        if (Test-Path -LiteralPath $key) {
            Get-ItemProperty -LiteralPath $key
        }
    }
}

function Get-KovaService {
    Get-CimInstance -ClassName Win32_Service -Filter "Name = 'KovaService'" -OperationTimeoutSec 5
}

function Wait-Until([string]$Description, [scriptblock]$Check) {
    $timer = [Diagnostics.Stopwatch]::StartNew()
    do {
        if (& $Check) { return }
        Start-Sleep -Milliseconds 500
    } while ($timer.Elapsed.TotalSeconds -lt 30)
    throw "Timed out waiting for $Description."
}

function Invoke-InstallerProcess([string]$Label, [string]$FilePath, [string]$Arguments) {
    Write-Host "Starting $Label at $FilePath"
    $options = @{
        FilePath = $FilePath
        ArgumentList = $Arguments
        WorkingDirectory = $temp
        RedirectStandardOutput = Join-Path $temp "$Label.stdout"
        RedirectStandardError = Join-Path $temp "$Label.stderr"
        PassThru = $true
    }
    $process = Start-Process @options
    try {
        if (-not $process.WaitForExit(120000)) {
            $process.Kill($true)
            throw "$Label exceeded 120 seconds."
        }
        Write-Host "$Label exit code $($process.ExitCode)"
        if ($process.ExitCode -ne 0) {
            throw "$Label failed with exit code $($process.ExitCode)."
        }
    } finally {
        $process.Dispose()
        foreach ($log in @($options.RedirectStandardOutput, $options.RedirectStandardError)) {
            Get-Content -LiteralPath $log -Tail 50 | ForEach-Object { Write-Host $_ }
        }
    }
}

function Get-Sha256([string]$Path) {
    (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Assert-PeProductVersion([string]$Path, [string]$Version) {
    $actual = (Get-Item -LiteralPath $Path).VersionInfo.ProductVersion
    if ($actual -ne $Version) {
        throw "Expected PE product version $Version at $Path, found '$actual'."
    }
}

function Assert-Installer([string]$Path, [string]$Version, [string]$ExpectedHash) {
    $hash = Get-Sha256 $Path
    if ($ExpectedHash -and $hash -ne $ExpectedHash) {
        throw "Installer $Version SHA-256 was $hash, expected $ExpectedHash."
    }
    Assert-PeProductVersion $Path $Version
    Write-Host "Installer $Version at $Path SHA-256 $hash"
}

function Test-ServiceCoreFile([string]$Name) {
    $Name -eq 'mihomo.exe' -or $Name.EndsWith('.dat', [StringComparison]::OrdinalIgnoreCase)
}

function Assert-CoreFile([string]$Path, [string]$ExpectedHash) {
    $hash = Get-Sha256 $Path
    if ($ExpectedHash -and $hash -ne $ExpectedHash) {
        throw "Core payload at $Path has SHA-256 $hash, expected $ExpectedHash."
    }
    Write-Host "Core payload at $Path SHA-256 $hash"
    $hash
}

function Assert-CorePayload([hashtable]$RetainedServiceCores = @{}) {
    foreach ($file in $coreHashes.Keys) {
        $appCoreHash = Assert-CoreFile (Join-Path $installDir "cores\$file") $coreHashes[$file]
        $servicePath = Join-Path $serviceCoreDir $file
        if ((Test-ServiceCoreFile $file) -and -not $RetainedServiceCores.ContainsKey($servicePath)) {
            $null = Assert-CoreFile $servicePath $appCoreHash
        }
    }
    foreach ($cached in $RetainedServiceCores.GetEnumerator()) {
        $null = Assert-CoreFile $cached.Key $cached.Value
    }
}

function Test-ServicePipe {
    # The service restricts application messages to enrolled Kova clients.
    $pipe = [IO.Pipes.NamedPipeClientStream]::new('.', 'kova-service', [IO.Pipes.PipeDirection]::InOut)
    try {
        $pipe.Connect(500)
        return $true
    } catch [TimeoutException], [IO.IOException] {
        return $false
    } finally {
        $pipe.Dispose()
    }
}

function Assert-Installed([string]$Version, [string]$ExpectedHash, [switch]$KeepMarker) {
    $entries = @(Get-UninstallEntry)
    if ($entries.Count -ne 1) {
        throw "Expected one machine-wide Kova uninstall entry, found $($entries.Count)."
    }
    $entry = $entries[0]
    if ($entry.DisplayVersion -ne $Version -or $entry.UninstallString.Trim('"') -ne $uninstaller -or
        -not (Test-Path -LiteralPath $uninstaller -PathType Leaf)) {
        throw "Kova $Version is not registered at $installDir."
    }
    $markerProperty = $entry.PSObject.Properties[$markerName]
    if ($KeepMarker -and (-not $markerProperty -or $markerProperty.Value -ne $marker)) {
        throw 'The original uninstall entry was replaced during an in-place install.'
    }

    Assert-PeProductVersion $appExe $Version
    $appHash = Get-Sha256 $appExe
    if ($ExpectedHash -and $appHash -ne $ExpectedHash) {
        throw "Installed app SHA-256 $appHash differs from expected $ExpectedHash."
    }
    Wait-Until 'KovaService to run and accept a named-pipe connection' {
        $service = Get-KovaService
        $service -and $service.State -eq 'Running' -and (Test-ServicePipe)
    }
    $service = Get-KovaService
    if (-not $service -or $service.State -ne 'Running' -or $service.StartMode -ne 'Auto' -or
        $service.StartName -ne 'LocalSystem' -or $service.ProcessId -eq 0) {
        throw 'Expected an automatic LocalSystem service with a running process.'
    }
    $process = Get-CimInstance -ClassName Win32_Process -Filter "ProcessId = $($service.ProcessId)" -OperationTimeoutSec 5
    if (-not $process -or $process.ExecutablePath -ne $serviceExe -or -not $process.CreationDate) {
        throw "SCM PID $($service.ProcessId) is not running $serviceExe."
    }
    $serviceHash = Get-Sha256 $serviceExe
    if ($serviceHash -ne $appHash) {
        throw "Running service SHA-256 $serviceHash differs from installed app SHA-256 $appHash."
    }
    Write-Host "Installed Kova PE $Version at $appExe SHA-256 $appHash"
    Write-Host "Running KovaService PID $($service.ProcessId) created $($process.CreationDate.ToString('o')) at $serviceExe SHA-256 $serviceHash"
    [pscustomobject]@{ ProcessId = $service.ProcessId; Created = $process.CreationDate; AppHash = $appHash }
}

function Assert-Fixtures {
    foreach ($fixture in $fixtureHashes.GetEnumerator()) {
        if ((Get-Sha256 $fixture.Key) -ne $fixture.Value) {
            throw "Synthetic user data changed at $($fixture.Key)."
        }
    }
    Write-Host 'Synthetic settings, profile index and profile body retained byte-for-byte.'
}

function Assert-Uninstalled {
    Wait-Until 'the service, install directories and uninstall registration to disappear' {
        -not (Get-KovaService) -and
        -not (Test-Path -LiteralPath $serviceDir) -and
        -not (Test-Path -LiteralPath $installDir) -and
        @(Get-UninstallEntry).Count -eq 0
    }
}

function Invoke-Uninstall([string]$Label, [switch]$Registered) {
    if ($Registered) {
        $entry = Get-UninstallEntry
        $registeredPath = $entry.UninstallString.Trim('"')
        if ($registeredPath -ne $uninstaller) {
            throw "Unexpected registered uninstaller path '$registeredPath'."
        }
        # The registered NSIS uninstaller launches a temporary child. Observe cleanup
        # after the registered launcher returns.
        Invoke-InstallerProcess $Label $registeredPath '/S'
    } else {
        # _?= keeps this copy in the foreground so we get the worker's exit code.
        $copy = Join-Path $temp "$Label.exe"
        Copy-Item -LiteralPath $uninstaller -Destination $copy
        Invoke-InstallerProcess $Label $copy "/S _?=$installDir"
    }
    Assert-Uninstalled
}

try {
    Assert-Uninstalled
    if (Test-Path -LiteralPath $dataDir) {
        throw "Expected a clean runner user profile at $dataDir."
    }
    New-Item -ItemType Directory -Path $temp | Out-Null
    $CandidateInstaller = (Resolve-Path -LiteralPath $CandidateInstaller).Path
    Write-Host $mode
    Assert-Installer $CandidateInstaller '0.4.1' $DraftInstallerSha256
    $candidateHash = if (-not $draftMode) { Get-Sha256 $CandidateApp }
    if ($StagedCores) {
        $staging = (Resolve-Path -LiteralPath $StagedCores).Path
        foreach ($file in Get-ChildItem -LiteralPath $staging -File) {
            $coreHashes[$file.Name] = Get-Sha256 $file.FullName
            Write-Host "Staged core payload at $($file.FullName) SHA-256 $($coreHashes[$file.Name])"
        }
        foreach ($file in $requiredCores) {
            if (-not $coreHashes.Contains($file)) {
                throw "Required payload '$file' is missing from $staging."
            }
        }
    } else {
        foreach ($file in $requiredCores) { $coreHashes[$file] = $null }
        $checks.Add('Compared newly seeded service core files with the installed application payload.')
    }

    $phase = 'v0.4.0 download and silent install'
    $baseline = Join-Path $temp 'Kova_0.4.0_Windows.exe'
    $baselineUrl = 'https://github.com/scarletjess77/kova/releases/download/v0.4.0/Kova_0.4.0_Windows.exe'
    Invoke-WebRequest -Uri $baselineUrl -OutFile $baseline -ConnectionTimeoutSeconds 20 -OperationTimeoutSeconds 60
    Assert-Installer $baseline '0.4.0' '30347706c2342d5e964c2518f348adcfb1228060995838c220cfc8976241ac8e'
    Invoke-InstallerProcess 'baseline-install' $baseline '/S'
    $baselineState = Assert-Installed '0.4.0'
    $checks.Add('Verified official v0.4.0 installer and its Program Files installation and service.')

    $phase = 'seed synthetic user data'
    $entry = Get-UninstallEntry
    New-ItemProperty -LiteralPath $entry.PSPath -Name $markerName -Value $marker -PropertyType String | Out-Null
    $profilesDir = Join-Path $dataDir 'profiles'
    New-Item -ItemType Directory -Path $profilesDir -Force | Out-Null
    $fixtureHashes = @{}
    $fixtures = @{
        'settings.json' = '{"theme":"dark","language":"en","active_profile":"windows-smoke","check_updates":false}'
        'profiles.json' = '{"profiles":[{"id":"windows-smoke","name":"Windows installer smoke","source":{"kind":"local"},"format":"clash"}]}'
        'profiles/windows-smoke.txt' = (@('proxies: []', 'proxy-groups: []', "rules: ['MATCH,DIRECT']") -join [Environment]::NewLine)
    }
    foreach ($fixture in $fixtures.GetEnumerator()) {
        $path = Join-Path $dataDir $fixture.Key
        Set-Content -LiteralPath $path -Value $fixture.Value -Encoding utf8
        $fixtureHashes[$path] = Get-Sha256 $path
    }

    $phase = 'in-place upgrade to v0.4.1'
    # The service installer seeds missing files and preserves its existing cache.
    $retainedServiceCores = @{}
    if (Test-Path -LiteralPath $serviceCoreDir -PathType Container) {
        foreach ($file in Get-ChildItem -LiteralPath $serviceCoreDir -File) {
            if (Test-ServiceCoreFile $file.Name) {
                $retainedServiceCores[$file.FullName] = Get-Sha256 $file.FullName
                Write-Host "Pre-upgrade service cache at $($file.FullName) SHA-256 $($retainedServiceCores[$file.FullName])"
            }
        }
    }
    $upgradeStarted = Get-Date
    Invoke-InstallerProcess 'upgrade-install' $CandidateInstaller '/S'
    $upgradedState = Assert-Installed '0.4.1' $candidateHash -KeepMarker
    if ($upgradedState.Created -lt $upgradeStarted -or $upgradedState.Created -le $baselineState.Created) {
        throw "Upgrade did not replace service process $($baselineState.ProcessId). Running PID is $($upgradedState.ProcessId)."
    }
    if ($upgradedState.AppHash -eq $baselineState.AppHash) {
        throw 'The upgrade left the baseline app bytes installed.'
    }
    $candidateHash = $upgradedState.AppHash
    Assert-CorePayload $retainedServiceCores
    Assert-Fixtures
    $checks.Add('Upgraded in place to v0.4.1, replaced the running service and retained registration and user data.')
    $checks.Add('Verified preservation of existing service core and routing files during upgrade.')

    $phase = 'repair a missing service with the same candidate installer'
    Invoke-InstallerProcess 'remove-service-for-repair' $appExe '--service-uninstall'
    Wait-Until 'the service to be removed before repair' {
        -not (Get-KovaService) -and -not (Test-Path -LiteralPath $serviceDir)
    }
    Invoke-InstallerProcess 'repair-install' $CandidateInstaller '/S'
    $null = Assert-Installed '0.4.1' $candidateHash -KeepMarker
    Assert-CorePayload
    Assert-Fixtures
    $checks.Add('Reinstalled the same candidate and restored the missing service.')

    $phase = 'silent uninstall after upgrade and repair'
    Invoke-Uninstall 'upgraded-uninstall' -Registered
    Assert-Fixtures
    $checks.Add('Used the registered silent uninstaller, observed cleanup and verified retained user data.')

    $phase = 'fresh v0.4.1 install and silent uninstall'
    Remove-Item -LiteralPath @($fixtureHashes.Keys)
    [IO.Directory]::Delete($profilesDir)
    [IO.Directory]::Delete($dataDir)
    Invoke-InstallerProcess 'fresh-install' $CandidateInstaller '/S'
    $null = Assert-Installed '0.4.1' $candidateHash
    Assert-CorePayload
    Invoke-Uninstall 'fresh-uninstall'
    $checks.Add('Installed v0.4.1 from a clean state and silently uninstalled it.')
    if ($StagedCores) {
        $checks.Add('Matched application payloads and newly seeded service files against pinned staging hashes.')
    }
} catch {
    $checks.Add("Failed during $phase. See the job log for the error.")
    Write-Host "Failed during $phase."
    try {
        Get-KovaService | Select-Object Name, State, ProcessId, ExitCode, ServiceSpecificExitCode, PathName |
            Format-List | Out-String | Write-Host
        Get-UninstallEntry | Select-Object DisplayVersion, InstallLocation, UninstallString |
            Format-List | Out-String | Write-Host
        $volumeRoot = [IO.Path]::GetPathRoot($installDir)
        foreach ($path in @($volumeRoot, $env:ProgramFiles, $installDir, $appExe, $serviceDir, $serviceExe)) {
            if (Test-Path -LiteralPath $path) {
                Get-Acl -LiteralPath $path | Select-Object Path, Owner, Sddl | Format-List |
                    Out-String | Write-Host
            }
        }
        $filter = @{ LogName = 'System'; ProviderName = 'Service Control Manager'; StartTime = $started }
        Get-WinEvent -FilterHashtable $filter -MaxEvents 100 -ErrorAction SilentlyContinue |
            Where-Object Message -Match 'KovaService|Kova TUN service' |
            Select-Object -First 20 TimeCreated, Id, Message | Format-List | Out-String | Write-Host
    } catch {
        Write-Host "Could not collect Windows diagnostics: $_"
    }
    throw
} finally {
    if ($env:GITHUB_STEP_SUMMARY) {
        @(
            "### Windows 0.4.1 $mode"
            foreach ($check in $checks) { "- $check" }
            ''
            'Service check covers SCM, the service process image and named-pipe readiness.'
            'Windows 11 GUI/UAC, signed updater and standard-user TUN require separate verification.'
        ) | Add-Content -LiteralPath $env:GITHUB_STEP_SUMMARY -Encoding utf8
    }
}
