# End-to-end test of a Clips bundle on a real Windows desktop (CI runner or a PC):
#   pwsh windows/smoke.ps1 -Bundle dist\Clips-x64 -Out smoke [-Audio] [-Installer dist\Clips-...-setup.exe] [-Runner]
# -Runner (CI only): close what a fresh runner image pops up over the desktop (Start menu, WSL prompt, OOBE).
# Records the real screen with Instant Replay, saves clips with the hotkey and the command line, records,
# checks every file (tracks, lengths, frame rate, per-app sound split with -Audio) and takes screenshots.
param([Parameter(Mandatory)] [string]$Bundle, [Parameter(Mandatory)] [string]$Out, [switch]$Audio, [string]$Installer, [switch]$Runner)
$ErrorActionPreference = "Continue"
$Bundle = (Resolve-Path $Bundle).Path
New-Item -ItemType Directory -Force $Out | Out-Null
$Out = (Resolve-Path $Out).Path
$exe = "$Bundle\bin\clips.exe"
$fails = [Collections.Generic.List[string]]::new()
function Check($ok, $what) { if ($ok) { Write-Host "ok   $what" } else { Write-Host "FAIL $what"; $fails.Add($what) } }
# Start a program and wait for that process only (PowerShell 7's Start-Process -Wait also waits for
# everything it leaves running, like the recorder an installer starts), killing it after $secs.
function Run($file, $argv, $secs = 120, $stdout) {
  $o = @{ FilePath = $file; PassThru = $true }
  if ($argv) { $o.ArgumentList = $argv }
  if ($stdout) { $o.RedirectStandardOutput = $stdout }
  $p = Start-Process @o; $null = $p.Handle
  if (-not $p.WaitForExit($secs * 1000)) { $p.Kill(); Check $false "$(Split-Path -Leaf $file) $argv finished within $secs s" }
  $p
}

# A profile of its own, and nothing from a development setup on PATH.
$env:XDG_DATA_HOME = "$Out\profile\data"; $env:XDG_CONFIG_HOME = "$Out\profile\config"; $env:XDG_CACHE_HOME = "$Out\profile\cache"
$env:PATH = "$env:SystemRoot\System32;$env:SystemRoot;$env:SystemRoot\System32\WindowsPowerShell\v1.0"
$env:CLIPS_QUIET = "1"
$clips = "$Out\Clips"
New-Item -ItemType Directory -Force "$env:XDG_DATA_HOME\clips", $clips | Out-Null

Add-Type -AssemblyName System.Windows.Forms, System.Drawing
Add-Type @"
using System; using System.Runtime.InteropServices;
public static class Mouse {
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern void mouse_event(uint f, int x, int y, uint d, UIntPtr e);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int cx, int cy, uint f);
  public static void OnTop(IntPtr h, bool on) { SetWindowPos(h, new IntPtr(on ? -1 : -2), 0, 0, 0, 0, 0x13); }
  public struct RECT { public int L, T, R, B; }
  public static void Drag(int x0, int y0, int x1, int y1, IntPtr target) {
    // At a hand's pace: a runner without a GPU can take a second to handle the press.
    SetCursorPos(x0, y0); System.Threading.Thread.Sleep(300); mouse_event(2, 0, 0, 0, UIntPtr.Zero); System.Threading.Thread.Sleep(1000);
    // The press activates Clips, which lifts it over the drop window: put that back on top.
    OnTop(target, true);
    for (int i = 1; i <= 30; i++) { SetCursorPos(x0 + (x1 - x0) * i / 30, y0 + (y1 - y0) * i / 30); mouse_event(1, 0, 0, 0, UIntPtr.Zero); System.Threading.Thread.Sleep(80); if (i % 10 == 0) OnTop(target, true); }
    System.Threading.Thread.Sleep(1500); mouse_event(4, 0, 0, 0, UIntPtr.Zero); } }
public static class Keys { [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
  public static void Chord(byte mod, byte key) { keybd_event(mod, 0, 0, UIntPtr.Zero); keybd_event(key, 0, 0, UIntPtr.Zero); System.Threading.Thread.Sleep(60);
    keybd_event(key, 0, 2, UIntPtr.Zero); keybd_event(mod, 0, 2, UIntPtr.Zero); } }
"@
function Screen($name) {
  $b = [Windows.Forms.Screen]::PrimaryScreen.Bounds
  $bmp = New-Object Drawing.Bitmap $b.Width, $b.Height
  [Drawing.Graphics]::FromImage($bmp).CopyFromScreen($b.Location, [Drawing.Point]::Empty, $b.Size)
  $bmp.Save("$Out\$name.png", [Drawing.Imaging.ImageFormat]::Png)
}
function Tone($freq, $secs, $player) {
  $rate = 44100; $n = $rate * $secs; $ms = New-Object IO.MemoryStream; $w = New-Object IO.BinaryWriter($ms)
  $w.Write([Text.Encoding]::ASCII.GetBytes("RIFF")); $w.Write([int](36 + $n * 2)); $w.Write([Text.Encoding]::ASCII.GetBytes("WAVEfmt "))
  $w.Write([int]16); $w.Write([int16]1); $w.Write([int16]1); $w.Write([int]$rate); $w.Write([int]($rate * 2)); $w.Write([int16]2); $w.Write([int16]16)
  $w.Write([Text.Encoding]::ASCII.GetBytes("data")); $w.Write([int]($n * 2))
  for ($i = 0; $i -lt $n; $i++) { $w.Write([int16](6000 * [Math]::Sin(2 * [Math]::PI * $freq * $i / $rate))) }
  $wav = "$Out\tone-$freq.wav"; [IO.File]::WriteAllBytes($wav, $ms.ToArray())
  Start-Process $player -ArgumentList "-NoProfile", "-Command", "(New-Object Media.SoundPlayer '$wav').PlaySync()" -WindowStyle Hidden -PassThru
}
function Probe($f, $what) { & "$Bundle\bin\ffprobe.exe" -v error -show_entries $what -of csv=p=0 $f }
function Level($f, $track, $freq) {
  # Three narrow band-passes: one is not steep enough to keep a tone an octave away out.
  $bp = "bandpass=f=$($freq):width_type=h:w=30"
  $af = if ($freq) { "$bp,$bp,$bp,volumedetect" } else { "volumedetect" }
  $o = & "$Bundle\bin\ffmpeg.exe" -hide_banner -nostdin -i $f -map "0:a:$track" -af $af -f null NUL 2>&1 | Select-String "max_volume: (-?[\d.]+)"
  if ($o) { [double]$o.Matches[0].Groups[1].Value } else { -999 }
}

# Settings: replay on, 15 s, Windows PowerShell on its own track (it plays one of the test tones).
$dir = $clips.Replace('\', '\\')
Set-Content "$env:XDG_DATA_HOME\clips\library.json" "{`"version`":2,`"clips`":{},`"folders`":[`"$dir`"],`"recorder`":{`"enabled`":true,`"seconds`":15,`"fps`":60,`"quality`":`"high`",`"mic`":false,`"apart`":[`"powershell`",`"tonebox2`"],`"save_key`":`"<Alt>F9`",`"record_key`":`"<Alt>F11`",`"dir`":`"$dir`"}}"

# Something that moves on screen: the app playing a test video.
& "$Bundle\bin\ffmpeg.exe" -v error -y -f lavfi -i "testsrc2=size=1280x720:rate=30:duration=90" -f lavfi -i "sine=frequency=300:duration=90" -c:v libx264 -preset ultrafast -c:a aac -shortest "$clips\moving.mp4"
Check (Test-Path "$clips\moving.mp4") "test video made with the bundled ffmpeg"

Screen "desktop-at-start"
$rec = Start-Process $exe -ArgumentList "--recorder" -PassThru -RedirectStandardError "$Out\recorder.log"
# Wait for things to happen rather than for fixed times: a small runner can take many seconds per step.
function WaitFor($what, $secs, $test) {
  $t = Get-Date
  while (-not (& $test)) {
    if (((Get-Date) - $t).TotalSeconds -gt $secs) { Check $false "$what within $secs s"; return }
    Start-Sleep -Milliseconds 250
  }
  Write-Host "     $what after $([math]::Round(((Get-Date) - $t).TotalSeconds, 1)) s"
}
WaitFor "screen capture starts" 90 { Select-String -Quiet "capture: video with" "$Out\recorder.log" -ErrorAction SilentlyContinue }
$captureStart = Get-Date
$env:CLIPS_SHOT = "$Out\app-playing.png"; $env:CLIPS_DELAY = "4"; $env:CLIPS_OPEN = "0"; $env:CLIPS_SHOT_AFTER = "40"
$gui = Start-Process $exe -PassThru -RedirectStandardError "$Out\app.log"
Remove-Item Env:CLIPS_SHOT, Env:CLIPS_DELAY, Env:CLIPS_OPEN, Env:CLIPS_SHOT_AFTER
WaitFor "the Clips window opens" 90 { (Get-Process -Id $gui.Id -ErrorAction SilentlyContinue).MainWindowHandle -ne 0 }
Start-Sleep 6
Check (-not $rec.HasExited) "recorder keeps running"
$second = Run $exe "--recorder" 30
Check ($second.ExitCode -eq 0) "a second recorder exits (one instance)"

# Drag the playing video out of Clips onto another app (a Windows Forms drop target, like Discord or Explorer).
$dropScript = @"
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
`$f = New-Object Windows.Forms.Form; `$f.Text = 'Drop here'; `$f.TopMost = `$true; `$f.AllowDrop = `$true; `$f.StartPosition = 'Manual'
`$f.Size = New-Object Drawing.Size(240, 200); `$f.Location = New-Object Drawing.Point(30, 260)
`$f.Add_DragEnter({ if (`$_.Data.GetDataPresent('FileDrop')) { `$_.Effect = 'Copy' } })
`$f.Add_DragDrop({ Add-Content '$Out\dropped.txt' (`$_.Data.GetData('FileDrop') -join "``n") })
`$t = New-Object Windows.Forms.Timer; `$t.Interval = 60000; `$t.Add_Tick({ `$f.Close() }); `$t.Start()
# Started with a hidden console, Windows applies that to the first window shown too: show it again.
Add-Type -Namespace W -Name U -MemberDefinition '[DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int c);'
`$s = New-Object Windows.Forms.Timer; `$s.Interval = 300; `$s.Add_Tick({ `$s.Stop(); [void][W.U]::ShowWindow(`$f.Handle, 1); `$f.TopMost = `$true; [Console]::WriteLine("shown: visible=`$(`$f.Visible) at `$(`$f.Bounds)") }); `$s.Start()
[Windows.Forms.Application]::Run(`$f)
"@
Set-Content "$Out\droptarget.ps1" $dropScript
$drop = Start-Process powershell.exe -ArgumentList "-NoProfile", "-STA", "-File", "$Out\droptarget.ps1" -WindowStyle Hidden -PassThru -RedirectStandardOutput "$Out\drop.log" -RedirectStandardError "$Out\drop-err.log"
WaitFor "the drop window shows" 90 { Select-String -Quiet "shown:" "$Out\drop.log" -ErrorAction SilentlyContinue }
Start-Sleep 1
Screen "drop-ready"
Write-Host "drop target: exited=$($drop.HasExited) window=$((Get-Process -Id $drop.Id -ErrorAction SilentlyContinue).MainWindowHandle) $(Get-Content "$Out\drop.log", "$Out\drop-err.log" -ErrorAction SilentlyContinue)"
$h = (Get-Process -Id $gui.Id).MainWindowHandle
$r = New-Object Mouse+RECT; [void][Mouse]::GetWindowRect($h, [ref]$r); [void][Mouse]::SetForegroundWindow($h)
# Runner pop-ups (WSL's update prompt) can open over Clips mid-test: pin Clips, then the drop window, on top.
if ($Runner) {
  # Not Windows Terminal: it hosts the runner and the drop window's console. Its WSL tab closes with wsl.
  Get-Process StartMenuExperienceHost, wsl, WWAHost, UserOOBEBroker -ErrorAction SilentlyContinue | Stop-Process -Force
  Start-Sleep 2
}
$dropWin = (Get-Process -Id $drop.Id).MainWindowHandle
[Mouse]::OnTop($h, $true); [Mouse]::OnTop($dropWin, $true)
$sa = [Windows.Forms.Screen]::PrimaryScreen.WorkingArea
Start-Sleep 1
Write-Host "window $($r.L),$($r.T)-$($r.R),$($r.B); screen $($sa.Right)x$($sa.Bottom)"
[Mouse]::Drag([int](($r.L + $r.R) / 2 + 60), [int]($r.T + ($r.B - $r.T) * 0.4), 150, 360, $dropWin)
Start-Sleep 2
Screen "after-drag"
$dropped = Get-Content "$Out\dropped.txt" -ErrorAction SilentlyContinue
Check ($dropped -like "*moving.mp4") "dragging the video drops the clip file into another app ($dropped)"
Remove-Item "$Out\dropped.txt" -ErrorAction SilentlyContinue
# The Drag to Share button, bottom right of the player (the window rectangle includes a 25 px shadow).
[Mouse]::Drag($r.R - 297, $r.B - 70, 150, 360, $dropWin)
Start-Sleep 2
$dropped = Get-Content "$Out\dropped.txt" -ErrorAction SilentlyContinue
Check ($dropped -like "*moving.mp4") "dragging Drag to Share drops the clip file into another app ($dropped)"
if (-not $drop.HasExited) { $drop.Kill() }
[Mouse]::OnTop($h, $false)

if ($Audio) {
  # 440 Hz from a renamed copy of PowerShell (desktop sound); 880 Hz from Windows PowerShell and 660 Hz from
  # another copy, each on its own track (two apps apart: the desktop track is then a mix of the other programs).
  Copy-Item "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe" "$Out\tonebox.exe"
  Copy-Item "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe" "$Out\tonebox2.exe"
  $a = Tone 440 4 "$Out\tonebox.exe"; $b = Tone 880 4 "powershell.exe"; $c = Tone 660 4 "$Out\tonebox2.exe"
  Start-Sleep 5
}
Screen "desktop-with-tray"
# The clip should be the full 15 s: give the replay buffer that long (plus margin) since capture started.
while (((Get-Date) - $captureStart).TotalSeconds -lt 19) { Start-Sleep -Milliseconds 250 }
[Keys]::Chord(0x12, 0x78)   # Alt+F9: save a clip
Start-Sleep 6
$cli = Run $exe "--save" 60 "$Out\cli-save.txt"
Check ($cli.ExitCode -eq 0) "clips --save works ($(Get-Content "$Out\cli-save.txt"))"
[Keys]::Chord(0x12, 0x7A)   # Alt+F11: start recording
Start-Sleep 5
[Keys]::Chord(0x12, 0x7A)   # and stop
Start-Sleep 6
# Quit through the pipe like the app does when Instant Replay is turned off.
$pipe = New-Object IO.Pipes.NamedPipeClientStream ".", "clips-recorder", ([IO.Pipes.PipeDirection]::InOut)
$pipe.Connect(5000); $sw = New-Object IO.StreamWriter($pipe); $sw.AutoFlush = $true; $sw.WriteLine("quit")
$reply = (New-Object IO.StreamReader($pipe)).ReadLine(); $pipe.Dispose()
Check ($reply -like "ok*") "pipe answers ($reply)"
Check ($rec.WaitForExit(15000)) "recorder quits on request"
if (-not $gui.WaitForExit(60000)) { $gui.Kill() }
Check (Test-Path "$Out\app-playing.png") "app screenshot"
Get-Content "$Out\recorder.log" | Write-Host
Get-Content "$Out\app.log" | Where-Object { $_ -notmatch "Theme parser|^\s*$" } | Write-Host

# The files.
$saved = @(Get-ChildItem -Recurse $clips -File -Filter "Clip_*.mp4")
$recs = @(Get-ChildItem -Recurse $clips -File -Filter "Recording_*.mp4")
Check ($saved.Count -eq 2) "two clips saved (hotkey + command line): $($saved.Count)"
Check ($recs.Count -eq 1) "one recording: $($recs.Count)"
Check (-not (Get-ChildItem "$clips\.incoming" -File -ErrorAction SilentlyContinue)) "no leftovers in .incoming"
foreach ($f in $saved + $recs) {
  $p = $f.FullName
  $streams = @(Probe $p "stream=codec_type,codec_name")
  $dur = [double](Probe $p "format=duration")
  $frames = [int](& "$Bundle\bin\ffprobe.exe" -v error -count_packets -select_streams v:0 -show_entries stream=nb_read_packets -of csv=p=0 $p)
  $names = (Get-Content "$($p):clips.tracks" -ErrorAction SilentlyContinue) -join " | "
  Write-Host "$($f.Name): $([math]::Round($dur,2)) s, $frames frames ($([math]::Round($frames / [math]::Max($dur, 0.1)))/s), streams: $($streams -join ', '), tracks: $names"
  Check ($streams[0] -eq "h264,video") "$($f.Name) has H.264 video"
  Check (@($streams | Where-Object { $_ -eq "aac,audio" }).Count -eq 3) "$($f.Name) has 3 AAC tracks (desktop, PowerShell, tonebox2)"
  Check ($names -like "* | powershell | tonebox2") "$($f.Name) track names stored ($names)"
  Check ($frames / [math]::Max($dur, 0.1) -ge 20) "$($f.Name) frame rate"
  & "$Bundle\bin\ffmpeg.exe" -v error -y -ss ([math]::Max($dur - 2, 0)) -i $p -frames:v 1 -vf scale=640:-2 "$Out\frame-$($f.BaseName).png"
}
if ($saved.Count) {
  $first = ($saved | Sort-Object Name)[0].FullName
  $d = [double](Probe $first "format=duration")
  Check ($d -ge 13 -and $d -le 18) "hotkey clip is about 15 s ($([math]::Round($d, 2)))"
  if ($Audio) {
    $desk440 = Level $first 0 440; $desk880 = Level $first 0 880; $desk660 = Level $first 0 660
    $app880 = Level $first 1 880; $app440 = Level $first 1 440; $two660 = Level $first 2 660; $two440 = Level $first 2 440; $two880 = Level $first 2 880
    Write-Host "desktop track: 440 Hz $desk440 dB, 880 Hz $desk880 dB, 660 Hz $desk660 dB; PowerShell track: 880 Hz $app880 dB, 440 Hz $app440 dB; tonebox2 track: 660 Hz $two660 dB, 440 Hz $two440 dB, 880 Hz $two880 dB"
    Check ($desk440 -gt -30) "desktop track has the desktop tone"
    Check ($app880 -gt -30) "PowerShell track has its tone"
    Check ($two660 -gt -30) "tonebox2 track has its tone"
    Check ($desk880 -lt $desk440 - 20) "PowerShell's tone is left out of the desktop track"
    Check ($desk660 -lt $desk440 - 20) "tonebox2's tone is left out of the desktop track"
    Check ($app440 -lt $app880 - 20) "the desktop tone is not on PowerShell's track"
    Check ($two440 -lt $two660 - 20 -and $two880 -lt $two660 - 20) "only tonebox2's tone is on its track"
  }
}

if ($Installer) {
  $app = "$env:LOCALAPPDATA\Programs\Clips"
  $null = Run (Resolve-Path $Installer).Path @("/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/CURRENTUSER") 300
  Check (Test-Path "$app\bin\clips.exe") "installer puts Clips in $app"
  Check (Test-Path "$env:APPDATA\Microsoft\Windows\Start Menu\Programs\Clips.lnk") "Start menu shortcut"
  $env:CLIPS_SHOT = "$Out\installed-app.png"; $env:CLIPS_DELAY = "4"; $env:CLIPS_SHOT_AFTER = "2"
  $null = Run "$app\bin\clips.exe" $null 60
  Remove-Item Env:CLIPS_SHOT
  Check (Test-Path "$Out\installed-app.png") "installed app starts"

  # Updates, end to end: as an old version, the latest release is new. --update downloads it; opening
  # Clips then installs it silently and opens the new version.
  $env:CLIPS_UPDATE_FROM = "0.0.1"
  $null = Run "$app\bin\clips.exe" @("--update") 300 "$Out\update.txt"
  $updates = "$env:XDG_CACHE_HOME\clips\updates"
  $setup = Get-ChildItem "$updates\Clips-*-windows-*-setup.exe" -ErrorAction SilentlyContinue | Select-Object -First 1
  Check ($setup) "clips --update downloads the latest installer ($(Get-Content "$Out\update.txt" -Raw))"
  if ($setup) {
    $latest = $setup.Name -replace '^Clips-(.*)-windows-.*$', '$1'
    $opened = Get-Date
    $null = Start-Process "$app\bin\clips.exe" -PassThru -RedirectStandardError "$Out\update-app.log"
    Remove-Item Env:CLIPS_UPDATE_FROM
    WaitFor "the update to $latest is installed" 300 { -not (Get-ChildItem "$updates\*.exe" -ErrorAction SilentlyContinue) -and (Get-Item "$app\bin\clips.exe" -ErrorAction SilentlyContinue).VersionInfo.ProductVersion -eq $latest }
    $gui = { Get-CimInstance Win32_Process -Filter "Name='clips.exe'" | Where-Object { $_.ExecutablePath -like "$app\*" -and $_.CommandLine -notlike "*--recorder*" -and $_.CreationDate -gt $opened } }
    WaitFor "the new version opens" 60 { & $gui }
    Check ((Get-Item "$app\bin\clips.exe").VersionInfo.ProductVersion -eq $latest) "Clips $latest is installed"
    Check (& $gui) "Clips opens again after the update"
    Check (-not (Get-ChildItem "$updates\*.exe" -ErrorAction SilentlyContinue)) "the installer is cleaned up"
    Get-Content "$updates\install.log" -ErrorAction SilentlyContinue | Out-File "$Out\install.log"
    Start-Sleep 5
    Screen "updated-app"
    Get-Process clips, gdbus -ErrorAction SilentlyContinue | Where-Object { $_.Path -like "$app\*" } | Stop-Process -Force
  }
  $un = Get-ChildItem "$app\unins*.exe" | Select-Object -First 1
  $null = Run $un.FullName @("/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART") 300
  Start-Sleep 3
  Check (-not (Test-Path $app)) "uninstall removes everything"
}

Get-Process clips, gdbus -ErrorAction SilentlyContinue | Where-Object { $_.Path -like "$Bundle*" } | Stop-Process -Force
if ($fails.Count) { Write-Host "`n$($fails.Count) FAILED:`n  $($fails -join "`n  ")"; exit 1 }
Write-Host "`nall checks passed"
