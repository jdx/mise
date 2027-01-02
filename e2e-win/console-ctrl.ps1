# Raise console control events at a process tree, for tests of how mise and its native shim
# handle Ctrl-C. Dot-source this from a Pester `BeforeAll`.
#
# Windows interrupts with a console control event rather than a signal, and only a process in a
# group of its own can be sent one without the test host receiving it too. The child's stdin is a
# pipe that only `Answer` writes to: `cmd.exe` stops to ask "Terminate batch job (Y/N)?" when it is
# interrupted while running a batch file, and a stdin at EOF would answer that question for it.

if (-not ('MiseConsoleCtrl' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;

public static class MiseConsoleCtrl
{
    [StructLayout(LayoutKind.Sequential)]
    private struct STARTUPINFO
    {
        public int cb;
        public IntPtr lpReserved, lpDesktop, lpTitle;
        public int dwX, dwY, dwXSize, dwYSize, dwXCountChars, dwYCountChars, dwFillAttribute, dwFlags;
        public short wShowWindow, cbReserved2;
        public IntPtr lpReserved2, hStdInput, hStdOutput, hStdError;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct PROCESS_INFORMATION
    {
        public IntPtr hProcess, hThread;
        public int dwProcessId, dwThreadId;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct SECURITY_ATTRIBUTES
    {
        public int nLength;
        public IntPtr lpSecurityDescriptor;
        public int bInheritHandle;
    }

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern bool CreateProcessW(string applicationName, StringBuilder commandLine,
        IntPtr processAttributes, IntPtr threadAttributes, bool inheritHandles, uint creationFlags,
        IntPtr environment, string currentDirectory, ref STARTUPINFO startupInfo,
        out PROCESS_INFORMATION processInformation);

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern IntPtr CreateFileW(string fileName, uint access, uint shareMode,
        ref SECURITY_ATTRIBUTES securityAttributes, uint creationDisposition, uint flags, IntPtr template);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool CreatePipe(out IntPtr readPipe, out IntPtr writePipe,
        ref SECURITY_ATTRIBUTES securityAttributes, uint size);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool GenerateConsoleCtrlEvent(uint ctrlEvent, uint processGroupId);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool CloseHandle(IntPtr handle);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool GetExitCodeProcess(IntPtr process, out uint exitCode);

    [DllImport("kernel32.dll")]
    private static extern uint GetConsoleCP();

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool AllocConsole();

    private const uint CREATE_NEW_PROCESS_GROUP = 0x00000200;
    private const uint CTRL_BREAK_EVENT = 1;
    private const uint STARTF_USESTDHANDLES = 0x00000100;
    private const uint GENERIC_WRITE = 0x40000000;
    private const uint FILE_SHARE_READ_WRITE = 0x00000003;
    private const uint CREATE_ALWAYS = 2;
    private const uint FILE_ATTRIBUTE_NORMAL = 0x00000080;

    // Kept alive for the life of the test host: closing the write end would put the child's
    // stdin at EOF, which is exactly what this test needs not to happen.
    private static IntPtr stdinWriteEnd = IntPtr.Zero;

    // Kept open so the exit status can still be read after the process is gone.
    private static IntPtr processHandle = IntPtr.Zero;

    public static bool EnsureConsole()
    {
        // A console without a window (CREATE_NO_WINDOW) has no GetConsoleWindow, but has a code page.
        return GetConsoleCP() != 0 || AllocConsole();
    }

    public static int Start(string commandLine, string workingDirectory, string outputPath)
    {
        // A previous test's handles, if it did not call Release.
        Release();

        var inheritable = new SECURITY_ATTRIBUTES();
        inheritable.nLength = Marshal.SizeOf(typeof(SECURITY_ATTRIBUTES));
        inheritable.bInheritHandle = 1;

        // Local until the launch succeeds, so a failure closes everything it opened.
        IntPtr stdinReadEnd = IntPtr.Zero, writeEnd = IntPtr.Zero, output = IntPtr.Zero;
        try
        {
            if (!CreatePipe(out stdinReadEnd, out writeEnd, ref inheritable, 0))
            {
                // The out values are unspecified on failure, so they are not ours to close.
                var error = Marshal.GetLastWin32Error();
                stdinReadEnd = IntPtr.Zero;
                writeEnd = IntPtr.Zero;
                throw new Win32Exception(error);
            }
            output = CreateFileW(outputPath, GENERIC_WRITE, FILE_SHARE_READ_WRITE,
                ref inheritable, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, IntPtr.Zero);
            if (output == new IntPtr(-1))
            {
                output = IntPtr.Zero;
                throw new Win32Exception(Marshal.GetLastWin32Error());
            }

            var startupInfo = new STARTUPINFO();
            startupInfo.cb = Marshal.SizeOf(typeof(STARTUPINFO));
            startupInfo.dwFlags = (int)STARTF_USESTDHANDLES;
            startupInfo.hStdInput = stdinReadEnd;
            startupInfo.hStdOutput = output;
            startupInfo.hStdError = output;

            PROCESS_INFORMATION info;
            if (!CreateProcessW(null, new StringBuilder(commandLine), IntPtr.Zero, IntPtr.Zero, true,
                    CREATE_NEW_PROCESS_GROUP, IntPtr.Zero, workingDirectory, ref startupInfo, out info))
            {
                throw new Win32Exception(Marshal.GetLastWin32Error());
            }
            CloseHandle(info.hThread);
            processHandle = info.hProcess;
            stdinWriteEnd = writeEnd;
            writeEnd = IntPtr.Zero;
            return info.dwProcessId;
        }
        finally
        {
            // The child holds its own copies of the read end and the log.
            if (stdinReadEnd != IntPtr.Zero) CloseHandle(stdinReadEnd);
            if (output != IntPtr.Zero) CloseHandle(output);
            if (writeEnd != IntPtr.Zero) CloseHandle(writeEnd);
        }
    }

    // Close the child's stdin and the process handle. Call after the last ExitCode read and once
    // the child no longer needs its stdin.
    public static void Release()
    {
        if (stdinWriteEnd != IntPtr.Zero)
        {
            CloseHandle(stdinWriteEnd);
            stdinWriteEnd = IntPtr.Zero;
        }
        if (processHandle != IntPtr.Zero)
        {
            CloseHandle(processHandle);
            processHandle = IntPtr.Zero;
        }
    }

    public static uint ExitCode()
    {
        uint code;
        if (!GetExitCodeProcess(processHandle, out code))
        {
            throw new Win32Exception(Marshal.GetLastWin32Error());
        }
        return code;
    }

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool WriteFile(IntPtr file, byte[] buffer, int count, out int written, IntPtr overlapped);

    // Type into the child's stdin, e.g. to answer cmd.exe's "Terminate batch job (Y/N)?".
    public static void Answer(string text)
    {
        var bytes = Encoding.ASCII.GetBytes(text);
        int written;
        if (!WriteFile(stdinWriteEnd, bytes, bytes.Length, out written, IntPtr.Zero))
        {
            throw new Win32Exception(Marshal.GetLastWin32Error());
        }
    }

    public static void Interrupt(int processGroupId)
    {
        if (!GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, (uint)processGroupId))
        {
            throw new Win32Exception(Marshal.GetLastWin32Error());
        }
    }
}
'@
}

# Windows keeps the parent PID of a process whose parent has exited, and reuses PIDs. So a PID
# that matches is a child only if it is not older than its parent. Without that check, a
# descendant that reuses the PID of an ancestor's dead parent makes the walk go in circles.
function Get-Descendants([int]$Root) {
    $all = Get-CimInstance Win32_Process -Property ProcessId, ParentProcessId, CreationDate `
        -OperationTimeoutSec 60 -ErrorAction Stop
    $started = @{}
    foreach ($process in $all) { $started[[int]$process.ProcessId] = $process.CreationDate }
    # A root that has exited still bounds its children: the tests started it after this host.
    if (-not $started.ContainsKey($Root)) { $started[$Root] = (Get-Process -Id $PID).StartTime }

    $seen = [Collections.Generic.HashSet[int]]::new()
    $null = $seen.Add($Root)
    $pending = [Collections.Generic.Queue[int]]::new()
    $pending.Enqueue($Root)
    $found = @()
    while ($pending.Count -gt 0) {
        $parent = $pending.Dequeue()
        foreach ($process in $all) {
            $id = [int]$process.ProcessId
            if ($process.ParentProcessId -eq $parent -and
                $process.CreationDate -ge $started[$parent] -and $seen.Add($id)) {
                $found += $id
                $pending.Enqueue($id)
            }
        }
    }
    return $found
}

function Wait-Until([scriptblock]$Condition, [int]$TimeoutSeconds) {
    $deadline = (Get-Date).AddSeconds($TimeoutSeconds)
    while ((Get-Date) -lt $deadline) {
        if (& $Condition) { return $true }
        Start-Sleep -Milliseconds 200
    }
    return & $Condition
}

# Open the processes now, so cleanup can end exactly these later even if their PIDs are reused.
function Get-ProcessHandles([int[]]$ProcessIds) {
    foreach ($id in $ProcessIds) {
        $process = Get-Process -Id $id -ErrorAction SilentlyContinue
        if ($process) {
            try {
                # Reading Handle is what makes .NET open the process handle.
                $null = $process.Handle
                $process
            } catch {
                # Already gone.
            }
        }
    }
}

# End processes saved by Get-ProcessHandles that are still running.
function Stop-SavedProcesses($Processes) {
    foreach ($process in $Processes) {
        if ($process.HasExited) { continue }
        $killError = $null
        try {
            $process.Kill()
        } catch {
            $killError = $_
            # Our handle is still open, so the PID cannot have been reused yet; check the start
            # time anyway before ending it by PID.
            $current = Get-Process -Id $process.Id -ErrorAction SilentlyContinue
            if ($current -and $current.StartTime -eq $process.StartTime) {
                taskkill /F /PID $process.Id 2>&1 | Out-Null
            }
        }
        # Either way the process ends asynchronously; wait so it lets go of the files it holds.
        if (-not $process.WaitForExit(5000)) {
            Write-Warning "could not end leftover process $($process.Id): $killError"
        }
    }
}

function Test-Running([int]$ProcessId) {
    return $null -ne (Get-Process -Id $ProcessId -ErrorAction SilentlyContinue)
}
