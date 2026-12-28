# Force-stop a running Scrapy crawl (the comparison crash test).
Get-CimInstance Win32_Process -Filter "Name = 'python.exe'" |
  Where-Object { $_.CommandLine -like '*runspider*' } |
  ForEach-Object {
    Write-Output ("killing " + $_.ProcessId)
    Stop-Process -Id $_.ProcessId -Force
  }
