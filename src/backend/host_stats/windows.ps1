$ErrorActionPreference = 'SilentlyContinue'
'os=Windows'
$os = Get-CimInstance Win32_OperatingSystem
if ($os.TotalVisibleMemorySize) { 'ram={0} {1}' -f ($os.TotalVisibleMemorySize - $os.FreePhysicalMemory), $os.TotalVisibleMemorySize }
if ($os.LastBootUpTime) { 'uptime={0}' -f [long]((Get-Date) - $os.LastBootUpTime).TotalSeconds }
$cpu = Get-CimInstance Win32_PerfFormattedData_PerfOS_Processor -Filter "Name='_Total'"
if ($null -ne $cpu.PercentProcessorTime) { 'cpu={0}' -f $cpu.PercentProcessorTime }
