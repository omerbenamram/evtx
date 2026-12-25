<#
.SYNOPSIS
    Writes a small NTFS volume with compressed event logs, as Windows lays them out.

.DESCRIPTION
    Makes a 40 MB virtual disk with one NTFS volume of the given cluster size and two
    compressed folders. It copies three sample logs into one, and has the Event Log service
    write a log of 8,000 events in the other. The two are laid out differently: see
    samples/ntfs_compressed/README.md, whose windows_* files are parts of such disks.

    Needs Windows PowerShell 5.1 and an elevated shell. The volume uses drive V: while the
    script runs. OutDir gets v<cluster size>.vhd and Probe<cluster size>-export.evtx, the log
    of the service as `wevtutil epl` exports it.
#>
param(
    [Parameter(Mandatory = $true)] [ValidateSet(512, 1024, 2048, 4096)] [int] $ClusterSize,
    [Parameter(Mandatory = $true)] [string] $OutDir
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2

$here = Split-Path -Parent $MyInvocation.MyCommand.Path
. (Join-Path $here 'Common.ps1')

$OutDir = Resolve-FullPath $OutDir
$samples = Resolve-FullPath (Join-Path $here '..\..\samples')
$disk = Join-Path $OutDir "v$ClusterSize.vhd"
$log = "Probe$ClusterSize"
$source = "ProbeSource$ClusterSize"
$commands = Join-Path $env:TEMP 'diskpart.txt'
New-Item -ItemType Directory -Force $OutDir | Out-Null

@"
create vdisk file="$disk" maximum=40 type=fixed
attach vdisk
create partition primary
format fs=ntfs unit=$ClusterSize quick
assign letter=V
"@ | Set-Content -Encoding ascii $commands
Exec diskpart @('/s', $commands)

New-Item -ItemType Directory V:\copied, V:\service | Out-Null
Exec compact @('/c', 'V:\copied', 'V:\service')
Copy-Item "$samples\security.evtx", "$samples\system.evtx", "$samples\post-Security.evtx" V:\copied

# The service, which runs as another user, writes this log.
Exec icacls @('V:\service', '/grant', '*S-1-1-0:(OI)(CI)F')
New-EventLog -LogName $log -Source $source
Exec wevtutil @('sl', $log, "/lfn:V:\service\$log.evtx", '/ms:20971520')
foreach ($i in 1..8000) {
    $message = "Event number $i of a log that the service writes to a compressed folder: $([guid]::NewGuid())"
    # The service can still be opening the log at its new place: a write then fails.
    for ($try = 1; ; $try++) {
        try {
            Write-EventLog -LogName $log -Source $source -EventId ($i % 1000) -EntryType Information -Message $message
            break
        } catch {
            if ($try -eq 10) { throw }
            Write-Warning "Event ${i}, try ${try}: $_"
            Start-Sleep 1
        }
    }
}
# A failed write that the service stored after all, or a write that went to another log, would
# give the events after it other record IDs than their numbers.
$count = (Get-WinEvent -ListLog $log).RecordCount
if ($count -ne 8000) { throw "$log has $count events, not 8000" }
Exec wevtutil @('epl', $log, (Join-Path $OutDir "$log-export.evtx"))
Write-VolumeCache V
Start-Sleep 3

# Where each log's clusters are.
foreach ($file in (Get-ChildItem V:\copied, V:\service -File)) {
    Exec fsutil @('file', 'queryextents', $file.FullName)
}

Exec wevtutil @('sl', $log, "/lfn:$env:SystemRoot\System32\winevt\Logs\$log.evtx")
"select vdisk file=`"$disk`"`r`ndetach vdisk" | Set-Content -Encoding ascii $commands
Exec diskpart @('/s', $commands)
Remove-EventLog -LogName $log
