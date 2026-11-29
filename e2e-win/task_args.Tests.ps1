Describe 'task argument quoting' {
    BeforeAll {
        $originalPath = Get-Location
        Set-Location TestDrive:

        @'
[tasks.type]
run = "type"

[tasks.argv]
run = "pwsh -NoProfile -File argv.ps1"

[tasks.piped_argv]
run = "echo start | pwsh -NoProfile -File argv.ps1"
'@ | Out-File -FilePath "mise.toml" -Encoding utf8

        # Prints each argument the child program receives, one per line.
        @'
foreach ($a in $args) { "<$a>" }
'@ | Out-File -FilePath "argv.ps1" -Encoding utf8

        # Create directory and file with spaces
        New-Item -ItemType Directory -Path "test dir" -Force | Out-Null
        Set-Content -Path "test dir\file.txt" -Value "test content"
    }

    AfterAll {
        Remove-Item -Path "test dir" -Recurse -Force -ErrorAction SilentlyContinue
        Remove-Item -Path "mise.toml" -Force -ErrorAction SilentlyContinue
        Remove-Item -Path "argv.ps1" -Force -ErrorAction SilentlyContinue
        Remove-Item -Path "injected.txt" -Force -ErrorAction SilentlyContinue
        Set-Location $originalPath
    }

    It 'handles file path with spaces' {
        $output = mise run type ".\test dir\file.txt"
        $output | Should -Match "test content"
    }

    It 'does not let a double quote in an argument end cmd quoting' {
        # cmd ignores the backslash in `\"`, so an argument quoted only for the child program
        # would end cmd's quoting at its inner quote and run the `type nul > injected.txt`.
        $payload = 'x" & type nul > injected.txt & rem "'
        $output = mise run argv $payload
        $LASTEXITCODE | Should -Be 0
        Test-Path "injected.txt" | Should -Be $false
        $output | Should -Be "<$payload>"
    }

    It 'escapes an argument that lands on the right side of a pipe' {
        # cmd parses each side of a pipe a second time, which undoes one level of escaping.
        $payload = 'x" & type nul > injected.txt & rem "'
        $output = mise run piped_argv $payload '%USERNAME%'
        $LASTEXITCODE | Should -Be 0
        Test-Path "injected.txt" | Should -Be $false
        $output | Should -Be @("<$payload>", '<%USERNAME%>')
    }

    It 'passes a percent sign through without expanding it' {
        $output = mise run argv '%USERNAME%' 'a %PATH% b'
        $LASTEXITCODE | Should -Be 0
        $output | Should -Be @('<%USERNAME%>', '<a %PATH% b>')
    }

    It 'errors instead of panicking when inline shell is empty' {
        $output = mise run --shell "   " type ".\test dir\file.txt" 2>&1 | Out-String
        $LASTEXITCODE | Should -Not -Be 0
        $output | Should -Match "inline shell is empty"
    }
}
