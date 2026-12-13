Describe 'mole' {
    It 'runs both mo and mole from the registry shorthand' {
        # The zip ships mo.exe and mole.ps1 but no `mole` launcher, so the
        # registry's postinstall writes mole.cmd.
        mise install mole@1.48.0-windows --force | Out-Null
        $LASTEXITCODE | Should -Be 0

        foreach ($command in 'mo', 'mole') {
            $output = mise x mole@1.48.0-windows -- $command --version
            $LASTEXITCODE | Should -Be 0
            ($output -join "`n") | Should -BeLike '*Mole version 1.48.0*'
        }
    }
}
