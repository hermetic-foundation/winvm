param([string]$XmlPath, [string]$PasswordPath, [string]$Account, [string]$ImageName)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
[xml]$answer = [System.IO.File]::ReadAllText($XmlPath, [System.Text.Encoding]::UTF8)
$ns = [System.Xml.XmlNamespaceManager]::new($answer.NameTable)
$ns.AddNamespace('u', 'urn:schemas-microsoft-com:unattend')
function Select-One([string]$Path) {
    $nodes = $answer.SelectNodes($Path, $ns)
    if ($nodes.Count -ne 1) { throw 'Answer XML structure assertion failed.' }
    return $nodes[0]
}
$local = Select-One '//u:settings[@pass="oobeSystem"]/u:component[@name="Microsoft-Windows-Shell-Setup"]/u:UserAccounts/u:LocalAccounts/u:LocalAccount'
$password = [System.IO.File]::ReadAllText($PasswordPath, [System.Text.Encoding]::UTF8) -replace '\r?\n$', ''
if ($local.Password.Value -cne $password) { throw 'Password XML escaping failed.' }
if ($local.Name -cne $Account) { throw 'Account XML escaping failed.' }
if ($local.Password.PlainText -ne 'true') { throw 'Password mode assertion failed.' }
$computerName = Select-One '//u:settings[@pass="specialize"]/u:component[@name="Microsoft-Windows-Shell-Setup"]/u:ComputerName'
if ($computerName.InnerText -cne '*') { throw 'Windows must generate the computer name independently of the local user.' }
$image = Select-One '//u:MetaData[u:Key="/IMAGE/NAME"]/u:Value'
if ($image.InnerText -cne $ImageName) { throw 'Image XML escaping failed.' }
if ($answer.SelectNodes('//u:AutoLogon', $ns).Count -ne 0) { throw 'Autologon must be absent.' }
$hide = Select-One '//u:OOBE/u:HideOnlineAccountScreens'
if ($hide.InnerText -ne 'true') { throw 'Online account screens must be hidden.' }
$path = Select-One '//u:settings[@pass="specialize"]/u:component[@name="Microsoft-Windows-Deployment"]/u:RunSynchronous/u:RunSynchronousCommand/u:Path'
if ($path.InnerText.Length -gt 259 -or $path.InnerText -notmatch 'WINVM' -or $path.InnerText -notmatch 'bootstrap.ps1.*-Stage') { throw 'Specialize staging command assertion failed.' }
$launcher = [System.IO.File]::ReadAllText((Join-Path (Split-Path $XmlPath) 'SetupComplete.cmd'))
if ($launcher -notmatch '\A@powershell\.exe [^\r\n]*bootstrap\.ps1[^\r\n]*\r\n\z' -or $launcher -match '-Stage') { throw 'SetupComplete launcher assertion failed.' }
$disk = Select-One '//u:DiskConfiguration/u:Disk'
if ($disk.DiskID -ne '0' -or $disk.WillWipeDisk -ne 'true') { throw 'Disk target assertion failed.' }
$partitions = @($disk.CreatePartitions.CreatePartition)
if ($partitions.Count -ne 3 -or $partitions[0].Type -ne 'EFI' -or $partitions[1].Type -ne 'MSR' -or $partitions[2].Type -ne 'Primary') { throw 'GPT partition layout assertion failed.' }
if ($partitions[2].Extend -ne 'true') { throw 'OS partition must consume remaining space.' }
foreach ($component in $answer.SelectNodes('//u:component', $ns)) {
    if ($component.processorArchitecture -ne 'amd64') { throw 'Non-x64 component in answer XML.' }
}
foreach ($script in @('bootstrap.ps1', 'run-provision.ps1')) {
    $tokens = $null
    $parseErrors = $null
    [System.Management.Automation.Language.Parser]::ParseFile((Join-Path (Split-Path $XmlPath) $script), [ref]$tokens, [ref]$parseErrors) | Out-Null
    if ($parseErrors.Count) { throw ($parseErrors | Out-String) }
}
Write-Output 'test-answer: XML and credential round-trip passed'
