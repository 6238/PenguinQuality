param([string]$Dir, [string]$Out, [int]$From, [int]$To, [int]$Cols = 3)
Add-Type -AssemblyName System.Drawing
$files = Get-ChildItem $Dir -Filter *.png | Sort-Object Name | Select-Object -Skip ($From - 1) -First ($To - $From + 1)
$tw = 900; $th = 650; $lab = 40
$rows = [math]::Ceiling($files.Count / $Cols)
$sheet = New-Object System.Drawing.Bitmap ($tw * $Cols), (($th + $lab) * $rows)
$g = [System.Drawing.Graphics]::FromImage($sheet); $g.Clear([System.Drawing.Color]::White)
$g.InterpolationMode = 'HighQualityBicubic'
$font = New-Object System.Drawing.Font 'Segoe UI', 18, ([System.Drawing.FontStyle]::Bold)
$i = 0
foreach ($f in $files) {
  $img = [System.Drawing.Image]::FromFile($f.FullName)
  $x = ($i % $Cols) * $tw; $y = [math]::Floor($i / $Cols) * ($th + $lab)
  $g.DrawString($f.BaseName, $font, [System.Drawing.Brushes]::Black, $x + 6, $y + 4)
  $s = [math]::Min(($tw - 10) / $img.Width, ($th - 10) / $img.Height)
  $g.DrawImage($img, $x + 5, $y + $lab, [int]($img.Width * $s), [int]($img.Height * $s))
  $img.Dispose(); $i++
}
$sheet.Save($Out)
