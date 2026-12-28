# Stop the three local origin servers used by the throughput test in report.md.
Get-CimInstance Win32_Process -Filter "Name = 'python.exe'" |
  Where-Object { $_.CommandLine -like '*http.server*8100*' -or $_.CommandLine -like '*http.server*8101*' -or $_.CommandLine -like '*http.server*8102*' } |
  ForEach-Object { Stop-Process -Id $_.ProcessId -Force; Write-Output ("stopped " + $_.ProcessId) }
