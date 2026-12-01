$dst = 'F:\整理\03-Rust项目\rust-seek\target\release'
Get-Process rust-seek -ErrorAction SilentlyContinue | Where-Object { $_.Path -like '*整理*' } | ForEach-Object { Stop-Process -Id $_.Id -Force }
for ($i=0; $i -lt 20; $i++) { if (-not (Get-Process rust-seek -ErrorAction SilentlyContinue)) { break }; Start-Sleep -Milliseconds 500 }
Copy-Item 'F:\projects\rust-seek\target\release\rust-seek.exe' (Join-Path $dst 'rust-seek.exe') -Force
Copy-Item 'F:\projects\rust-seek\target\release\seek.exe' (Join-Path $dst 'seek.exe') -Force
$sha = (Get-FileHash (Join-Path $dst 'rust-seek.exe') -Algorithm SHA256).Hash.Substring(0,16)
$p = Start-Process -FilePath (Join-Path $dst 'rust-seek.exe') -ArgumentList '--hidden' -PassThru
Start-Sleep -Seconds 40
$seek = Join-Path $dst 'seek.exe'
$z = @(); 1..8 | ForEach-Object { $t = Measure-Command { & $seek --search 'zzz_no_such_9f3a' --json | Out-Null }; $z += [math]::Round($t.TotalMilliseconds,0) }
Write-Output ('deployed_sha=' + $sha + ' zero_hit_cli_ms=' + ($z -join ','))
Get-Content (Join-Path $env:LOCALAPPDATA 'rust-seek\stats.json') -Raw