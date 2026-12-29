Describe 'Sandbox lifetime' {
    It 'refuses an existing explicit run root without changing it' {
        $existing = Join-Path $script:context.Root 'existing-run'
        New-Item -ItemType Directory -Path $existing | Out-Null
        $sentinel = Join-Path $existing 'sentinel.txt'
        Set-Content -LiteralPath $sentinel -Value 'prior run'

        { New-TestEnvironment -RunRoot $existing } | Should -Throw '*must be a new directory*'

        Get-Content -LiteralPath $sentinel | Should -BeExactly 'prior run'
        @(Get-ChildItem -LiteralPath $existing).Count | Should -Be 1
    }

    It 'cannot acquire a directory claimed by another allocator during admission' {
        $script:contestedRoot = Join-Path $script:context.Root 'contested-run'
        $sentinel = Join-Path $script:contestedRoot 'competing.txt'
        $script:competingMarker = $sentinel
        Mock Test-Path -ParameterFilter { $LiteralPath -eq $script:contestedRoot } {
            [IO.Directory]::CreateDirectory($script:contestedRoot) | Out-Null
            [IO.File]::WriteAllText($script:competingMarker, 'competing allocator')
            return $false
        }

        { New-TestEnvironment -RunRoot $script:contestedRoot } | Should -Throw '*must be a new directory*'
        [IO.File]::ReadAllText($sentinel) | Should -BeExactly 'competing allocator'
        @(Get-ChildItem -LiteralPath $script:contestedRoot).Count | Should -Be 1
    }

    It 'removes its own junction without deleting the outside target' {
        $owned = New-TestEnvironment -Parent $script:context.Root
        $outside = New-Item -ItemType Directory -Path (Join-Path $script:context.Root 'outside')
        $sentinel = Join-Path $outside.FullName 'sentinel.txt'
        Set-Content -LiteralPath $sentinel -Value 'outside sandbox'
        New-Item -ItemType Junction -Path (Join-Path $owned.Root 'Content.IE5') -Target $outside.FullName | Out-Null

        Complete-TestEnvironment -Context $owned -Passed

        $owned.Root | Should -Not -Exist
        Get-Content -LiteralPath $sentinel | Should -BeExactly 'outside sandbox'
    }

    It 'unlinks read-only files without changing the attributes of an outside hard link' {
        $owned = New-TestEnvironment -Parent $script:context.Root
        $sentinel = Join-Path $script:context.Root 'read-only-sentinel.txt'
        $ordinary = Join-Path $owned.Root 'read-only.txt'
        Set-Content -LiteralPath $sentinel -Value 'outside sandbox'
        Set-Content -LiteralPath $ordinary -Value 'inside sandbox'
        New-Item -ItemType HardLink -Path (Join-Path $owned.Root 'read-only-hardlink.txt') -Target $sentinel | Out-Null
        [IO.File]::SetAttributes($sentinel, [IO.FileAttributes]::ReadOnly)
        [IO.File]::SetAttributes($ordinary, [IO.FileAttributes]::ReadOnly)

        Complete-TestEnvironment -Context $owned -Passed

        $owned.Root | Should -Not -Exist
        Get-Content -LiteralPath $sentinel | Should -BeExactly 'outside sandbox'
        ([IO.File]::GetAttributes($sentinel) -band [IO.FileAttributes]::ReadOnly) | Should -Be ([IO.FileAttributes]::ReadOnly)
    }

    It 'refuses an extended-length spelling inside an inherited profile' {
        $inheritedProfile = Join-Path $script:context.Root 'inherited'
        $inside = Join-Path $inheritedProfile 'run'
        New-Item -ItemType Directory -Path $inheritedProfile | Out-Null
        $savedAppData = $env:APPDATA
        try {
            $env:APPDATA = $inheritedProfile
            foreach ($spelling in @($inside, ('\\?\' + $inside))) {
                { New-TestEnvironment -RunRoot $spelling } | Should -Throw '*inherited profile*'
            }
            $inside | Should -Not -Exist
        } finally {
            $env:APPDATA = $savedAppData
        }
    }

    It 'keeps a failed run and reports its exact sandbox path' {
        $owned = New-TestEnvironment -Parent $script:context.Root

        Complete-TestEnvironment -Context $owned -WarningVariable retained -WarningAction SilentlyContinue

        $owned.Root | Should -Exist
        [string]$retained | Should -BeLike "*$($owned.Root)*"
        Complete-TestEnvironment -Context $owned -Passed
    }
}

AfterAll {
    $ownedEnvironment = Get-Variable context -Scope Script -ValueOnly -ErrorAction SilentlyContinue
    if ($ownedEnvironment) {
        Complete-PesterTestEnvironment $ownedEnvironment (Get-Variable ____Pester -ValueOnly -ErrorAction SilentlyContinue)
    }
}

BeforeAll {
    . (Join-Path $PSScriptRoot 'TestEnvironment.ps1')
    $script:collectorPath = $env:CODEX_SESSIONS_COLLECTOR_EXE
    if (-not $script:collectorPath) {
        $script:collectorPath = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../../collector/target/debug/codex-sessions-collector.exe'))
    }
    if (-not (Test-Path -LiteralPath $script:collectorPath -PathType Leaf)) {
        throw "These tests require the collector at '$script:collectorPath'. Build it with cargo build --locked --bin codex-sessions-collector from collector/, or use scripts/test_scripts.ps1."
    }
    $script:context = New-TestEnvironment
}
Describe 'Shared PowerShell test profile boundary' {
    It 'reuses pre-resolved packages for approved Flutter test commands' {
        $app = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../../app'))
        $flutter = Join-Path $script:context.Root 'flutter.bat'
        Set-Content -LiteralPath $flutter -Value '@echo %*' -Encoding Ascii
        $savedPath = $env:PATH
        try {
            $env:PATH = $script:context.Root + ';' + $savedPath
            Invoke-TestProcess $script:context $flutter @('test') -WorkingDirectory $app |
                Should -BeExactly 'test --no-pub'
            Invoke-TestProcess $script:context $flutter @('test', 'integration_test') -WorkingDirectory $app |
                Should -BeExactly 'test integration_test --no-pub'
            $target = 'test/commands/windows_command_line_test.dart'
            Invoke-TestProcess $script:context $flutter @('test', '--machine', $target) -WorkingDirectory $app |
                Should -BeExactly "test --machine $target --no-pub"
            { Invoke-TestProcess $script:context $flutter @('test', '--unlisted') -WorkingDirectory $app } |
                Should -Throw '*rejected executable/arguments*'
        } finally {
            $env:PATH = $savedPath
        }
    }

    It 'passes <Kind> PUB_CACHE safely to a native child' -ForEach @(
        @{ Kind = 'absent' }, @{ Kind = 'empty' }, @{ Kind = 'absolute' }
    ) {
        $saved = [Environment]::GetEnvironmentVariable('PUB_CACHE', 'Process')
        $python = (Get-Command python -CommandType Application -ErrorAction Stop | Select-Object -First 1).Source
        $cache = Join-Path $script:context.Root 'custom pub cache'
        try {
            $value = switch ($Kind) {
                'absolute' { $cache }
                'empty' { '' }
                'absent' { [NullString]::Value }
            }
            [Environment]::SetEnvironmentVariable('PUB_CACHE', $value, 'Process')
            $isolated = New-TestEnvironment -Parent $script:context.Root
            Invoke-TestEnvironment $isolated {
                $actual = & $python -I -c "import os; print(os.environ.get('PUB_CACHE', '<absent>'))"
                $LASTEXITCODE | Should -Be 0
                if ($Kind -eq 'absolute') {
                    $actual | Should -BeExactly $cache
                } else {
                    $actual | Should -BeExactly '<absent>'
                }
            }
        } finally {
            if ($null -eq $saved) { $saved = [NullString]::Value }
            [Environment]::SetEnvironmentVariable('PUB_CACHE', $saved, 'Process')
        }
    }

    It 'roundtrips absent and empty environment entries after <Mode>' -ForEach @(
        @{ Mode = 'success' }, @{ Mode = 'exception' }, @{ Mode = 'native nonzero exit' }
    ) {
        $keys = @('PUB_CACHE', 'HOME', 'INCLUDE', 'CXV_TEST_INHERITED_SENTINEL')
        $saved = [Environment]::GetEnvironmentVariables('Process')
        $python = (Get-Command python -CommandType Application -ErrorAction Stop | Select-Object -First 1).Source
        $probe = "import os,json; print(json.dumps({k:os.environ.get(k) for k in 'PUB_CACHE HOME INCLUDE CXV_TEST_INHERITED_SENTINEL'.split()}))"
        try {
            foreach ($key in @('PUB_CACHE', 'HOME')) { [Environment]::SetEnvironmentVariable($key, [NullString]::Value, 'Process') }
            [Environment]::SetEnvironmentVariable('INCLUDE', '', 'Process')
            # .NET Framework removes a variable when assigned an empty string.
            $emptySupported = [Environment]::GetEnvironmentVariables('Process').Contains('INCLUDE')
            [Environment]::SetEnvironmentVariable('CXV_TEST_INHERITED_SENTINEL', 'inherited', 'Process')
            $isolated = New-TestEnvironment -Parent $script:context.Root
            $operation = {
                Invoke-TestEnvironment $isolated {
                    $native = (& $python -I -c $probe) | ConvertFrom-Json
                    $null -eq $native.CXV_TEST_INHERITED_SENTINEL | Should -BeTrue
                    [Environment]::GetEnvironmentVariables('Process').Contains('CXV_TEST_INHERITED_SENTINEL') | Should -BeFalse
                    $native.HOME | Should -Be $isolated.Variables['HOME']
                    $null -eq $native.PUB_CACHE | Should -BeTrue
                    ($null -ne $native.INCLUDE) | Should -Be $emptySupported
                    if ($emptySupported) { $native.INCLUDE | Should -BeExactly '' }
                    if ($Mode -eq 'exception') { throw 'environment roundtrip probe' }
                }
            }
            if ($Mode -eq 'exception') {
                $operation | Should -Throw '*environment roundtrip probe*'
            } elseif ($Mode -eq 'native nonzero exit') {
                Invoke-TestProcess $isolated $env:ComSpec @('/d', '/c', 'exit 7')
                $LASTEXITCODE | Should -Be 7
            } else { & $operation }
            $restored = [Environment]::GetEnvironmentVariables('Process')
            foreach ($key in @('PUB_CACHE', 'HOME')) { $restored.Contains($key) | Should -BeFalse }
            $restored.Contains('INCLUDE') | Should -Be $emptySupported
            if ($emptySupported) { $restored['INCLUDE'] | Should -BeExactly '' }
            $restored['CXV_TEST_INHERITED_SENTINEL'] | Should -BeExactly 'inherited'
            $native = (& $python -I -c $probe) | ConvertFrom-Json
            $null -eq $native.PUB_CACHE | Should -BeTrue
            $null -eq $native.HOME | Should -BeTrue
            ($null -ne $native.INCLUDE) | Should -Be $emptySupported
            if ($emptySupported) { $native.INCLUDE | Should -BeExactly '' }
            $native.CXV_TEST_INHERITED_SENTINEL | Should -BeExactly 'inherited'
        } finally {
            foreach ($key in $keys) {
                $value = if ($saved.Contains($key)) { $saved[$key] } else { [NullString]::Value }
                [Environment]::SetEnvironmentVariable($key, $value, 'Process')
            }
        }
    }
    It 'admits both exact NoProfile sampler child forms under strict mode' {
        Set-StrictMode -Version Latest
        $hostPath = 'C:\Program Files\PowerShell\7\pwsh.exe'
        $scriptPath = Join-Path $PSScriptRoot '../benchmark_scan_memory.ps1'
        $scriptPath = [IO.Path]::GetFullPath($scriptPath)
        $arguments = @('-NoProfile','-ExecutionPolicy','Bypass','-File',$scriptPath,'-Mode','InternalSelfTestChild','-ChildExitCode','7')
        { Assert-TestLaunch $script:context $hostPath $arguments } | Should -Not -Throw
        { Assert-TestLaunch $script:context $hostPath ($arguments + @('-ChildAllocationMb','32')) } | Should -Not -Throw
    }
    It 'rejects system variables pointing into a profile' {
        $variables = @{} + $script:context.Variables
        foreach ($key in @('SYSTEMROOT','WINDIR','COMSPEC','PROGRAMDATA','PROGRAMFILES','SYSTEMDRIVE')) {
            $variables[$key] = Join-Path $script:context.Variables['APPDATA'] 'poison-system'
        }
        $poisoned = [pscustomobject]@{Root=$script:context.Root;Keys=$script:context.Keys;Original=$script:context.Original;Variables=$variables}
        { Assert-TestEnvironment $poisoned } | Should -Throw '*system*'
    }
    It 'rejects external and unregistered loopback hub endpoints before launch' {
        foreach ($url in @('https://example.invalid','http://127.0.0.1:12345')) {
            { Assert-TestLaunch $script:context $script:collectorPath @('codex','verify','--hub-url',$url) } | Should -Throw '*endpoint*'
        }
        $listener = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0)
        $listener.Start()
        try {
            $url = 'http://127.0.0.1:' + $listener.LocalEndpoint.Port
            Register-TestEndpoint $script:context $url
            { Assert-TestLaunch $script:context $script:collectorPath @('codex','verify','--hub-url',$url) } | Should -Not -Throw
        } finally { $listener.Stop() }
    }
    It 'rejects quoted and unsupported TOML keys before spawning' {
        $settings = Join-Path $script:context.Root 'quoted.toml'
        Set-Content $settings "[paths]`n`"windows_codex_path`" = 'C:\synthetic-real-profile\sessions'"
        { Assert-TestSettingsFile $script:context $settings } | Should -Throw '*isolation*'
    }
    It 'denies unlisted executables and arbitrary inherited environment entries' {
        foreach ($tool in @('schtasks.exe', 'reg.exe', 'powershell.exe', 'wsl.exe', 'unknown.exe')) {
            { Assert-TestLaunch $script:context $tool @('/Create') } | Should -Throw '*isolation*'
        }
        $script:context.Variables.ContainsKey('PSModulePath') | Should -BeFalse
    }
    It 'rejects positional ingest input before spawn' {
        { Invoke-TestProcess $script:context 'missing-native-probe.exe' @('codex', 'ingest', 'C:\synthetic-real-profile\input', '--db', (Join-Path $script:context.Root 'owned.sqlite')) } | Should -Throw '*isolation rejected*'
    }
    It 'redirects every profile-derived default' {
        foreach ($key in $script:context.Keys) {
            { Assert-TestPath $script:context $script:context.Variables[$key] } | Should -Not -Throw
        }
        Invoke-TestEnvironment $script:context {
            $env:LOCALAPPDATA | Should -Be $script:context.Variables['LOCALAPPDATA']
            $env:APPDATA | Should -Be $script:context.Variables['APPDATA']
        }
    }
    It 'rejects every escaped profile override before attempting to spawn' {
        foreach ($key in $script:context.Keys) {
            $override = @{}; $override[$key] = Join-Path (Split-Path $script:context.Root) 'synthetic-real-profile'
            { Invoke-TestProcess $script:context 'missing-native-isolation-probe.exe' @('version') -Environment $override } | Should -Throw '*isolation rejected*'
        }
    }
    It 'rejects an unknown collector path variable' {
        { Invoke-TestProcess $script:context 'missing-native-isolation-probe.exe' -Environment @{CODEX_SESSIONS_COLLECTOR_FUTURE_LOG='C:\synthetic-real-profile\log'} } | Should -Throw '*isolation rejected*'
    }
    It 'rejects escaped settings values before native parsing' {
        $settings = Join-Path $script:context.Root 'unsafe.toml'
        Set-Content -LiteralPath $settings -Value "[paths]`nwindows_codex_path = 'C:\synthetic-real-profile\sessions'"
        { Invoke-TestProcess $script:context 'missing-native-isolation-probe.exe' @('scan', '--settings', $settings) } | Should -Throw '*isolation rejected*'
    }
    It 'rejects junction traversal even when lexically owned' {
        $context = New-TestEnvironment -Parent $script:context.Root
        $external = New-TestEnvironment -Parent $script:context.Root
        $link = Join-Path $context.Root 'escape'
        New-Item -ItemType Junction -Path $link -Target $external.Root | Out-Null
        try { { Assert-TestPath $context (Join-Path $link 'log') } | Should -Throw '*reparse*' }
        finally { [IO.Directory]::Delete($link) }
    }
    It 'fails fast for a packaged viewer before Registry or Task Scheduler can be touched' {
        { Start-TestProcess -Context $script:context -FilePath 'codex_session_viewer.exe' } | Should -Throw '*refuses normal packaged-viewer startup*'
    }
    It 'starts native probes with the same guarded environment' {
        $child = Start-TestProcess -Context $script:context -FilePath $script:collectorPath -ArgumentList @('version') -RedirectOutput
        try {
            $output = $child.StandardOutput.ReadToEnd()
            $child.WaitForExit()
            $child.ExitCode | Should -Be 0
            $output | Should -Not -BeNullOrEmpty
        } finally { $child.Dispose() }
    }
    It 'preserves native nonzero exits for build step failure reporting' {
        Invoke-TestProcess -Context $script:context -FilePath $env:ComSpec -ArgumentList @('/d', '/c', 'exit 7')
        $LASTEXITCODE | Should -Be 7
    }
    It 'does not read poisoned inherited default settings' {
        $poison = New-TestEnvironment -Parent $script:context.Root
        $sentinel = Join-Path $poison.Variables['APPDATA'] 'CodexSessionViewer/settings.toml'
        [IO.Directory]::CreateDirectory((Split-Path $sentinel)) | Out-Null
        [IO.File]::WriteAllText($sentinel, 'POISONED_INHERITED_SETTINGS = [')
        $saved = $env:APPDATA
        try {
            $env:APPDATA = $poison.Variables['APPDATA']
            $isolated = New-TestEnvironment -Parent $script:context.Root
            $db = Join-Path $isolated.Root 'sentinel.sqlite'
            $output = Invoke-TestProcess $isolated $script:collectorPath @('codex','scan','--standalone',$db,'--no-wsl-projects','--json')
            $LASTEXITCODE | Should -Be 0
            ($output -join '') | Should -Not -Match 'POISONED_INHERITED_SETTINGS'
            [IO.File]::ReadAllText($sentinel) | Should -Be 'POISONED_INHERITED_SETTINGS = ['
        } finally { $env:APPDATA = $saved }
    }
}
