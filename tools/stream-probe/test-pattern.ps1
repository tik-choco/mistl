# Local interactive WGC fixture. The video rectangle is 120,120,640,360
# within a borderless 960x600 window. The bands mirror pattern.mjs.
param([string]$Title = 'Stream Probe Test Pattern',
      [int]$Seconds = 60)

Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$form = New-Object Windows.Forms.Form
$form.Text = $Title
$form.ClientSize = New-Object Drawing.Size(960,600)
$form.FormBorderStyle = 'None'
$form.StartPosition = 'CenterScreen'
$form.BackColor = [Drawing.Color]::FromArgb(105,105,105)
$form.KeyPreview = $true
$form.Add_KeyDown({ if ($_.KeyCode -eq 'Escape') { $form.Close() } })
$script:counter = 0
$script:started = [Diagnostics.Stopwatch]::StartNew()
$form.Add_Paint({
    param($sender, $e)
    $g = $e.Graphics
    $c = [uint64]($script:counter -band 0xffffff)
    $check = ($c -bxor ($c -shr 8) -bxor ($c -shr 16) -bxor 0xa5) -band 0xff
    $clock = [uint64][DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds() -band 0xffffffffL
    $words = @(($c -bor ($check -shl 24)), $clock)
    $g.FillRectangle([Drawing.Brushes]::SlateGray,120,120,640,360)
    for ($b = 0; $b -lt 2; $b++) {
        for ($i = 0; $i -lt 32; $i++) {
            $brush = if ($words[$b] -band (1L -shl $i)) {
                [Drawing.Brushes]::White
            } else {
                [Drawing.Brushes]::Black
            }
            $g.FillRectangle($brush, (120 + $i * 20), (120 + $b * 30), 20,30)
        }
    }
    $g.DrawString("Frame $c", $form.Font, [Drawing.Brushes]::White, 125,200)
    $script:counter++
})
$timer = New-Object Windows.Forms.Timer
$timer.Interval = 33
$timer.Add_Tick({
    if ($script:started.Elapsed.TotalSeconds -ge $Seconds) { $form.Close() }
    else { $form.Invalidate() }
})
$timer.Start()
[void]$form.ShowDialog()
$timer.Dispose()
$form.Dispose()
