Describe 'Get-Descendants' {
    BeforeAll {
        . "$PSScriptRoot\console-ctrl.ps1"

        $script:Now = Get-Date
        function script:New-FakeProcess([int]$Id, [int]$Parent, [int]$Age) {
            [pscustomobject]@{
                ProcessId = $Id; ParentProcessId = $Parent; CreationDate = $script:Now.AddSeconds(-$Age)
            }
        }
    }

    # A process outlives its parent and keeps the dead parent's PID. Once a descendant got that
    # PID, the walk never ended and the job ran into its timeout (#18274).
    It 'ends when a descendant reuses the PID of an ancestor''s dead parent' {
        Mock Get-CimInstance {
            New-FakeProcess 10 40 -Age 100  # its parent, the first process 40, has exited
            New-FakeProcess 20 10 -Age 50
            New-FakeProcess 30 20 -Age 10
            New-FakeProcess 40 30 -Age 5
            New-FakeProcess 50 40 -Age 1
        }

        Get-Descendants 20 | Should -Be @(30, 40, 50)
    }

    It 'leaves out processes older than a root that has exited' {
        Mock Get-CimInstance {
            New-FakeProcess 30 20 -Age 1000000
            New-FakeProcess 40 20 -Age -5
        }

        Get-Descendants 20 | Should -Be 40
    }

    It 'ends on processes created at the same time' {
        Mock Get-CimInstance {
            New-FakeProcess 20 30 -Age 5
            New-FakeProcess 30 20 -Age 5
        }

        Get-Descendants 20 | Should -Be 30
    }
}
