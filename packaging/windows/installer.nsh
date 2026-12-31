; The page of the app needs WebView2, which Windows 11 has and Windows 10 may not.
!macro customInstall
  ReadRegStr $0 HKLM "SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}" "pv"
  ${if} $0 == ""
    ReadRegStr $0 HKLM "SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}" "pv"
  ${endIf}
  ${if} $0 == ""
    ReadRegStr $0 HKCU "SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}" "pv"
  ${endIf}
  ${if} $0 == ""
  ${orIf} $0 == "0.0.0.0"
    DetailPrint "WebView2"
    ExecWait '"$INSTDIR\resources\MicrosoftEdgeWebview2Setup.exe" /silent /install' $0
  ${endIf}
!macroend
