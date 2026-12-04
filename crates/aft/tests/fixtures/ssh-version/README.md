# Windows OpenSSH version vector

`windows-ssh-v.txt` is the stderr from running
`C:/Windows/System32/OpenSSH/ssh.exe -V` on the native Windows build runner
`ck-motor` (exit 0). Its version line is:

```text
OpenSSH_for_Windows_9.5p2, LibreSSL 3.8.2
```

The explicit system path avoids Git Bash's bundled OpenSSH, which uses the
non-Windows banner spelling.
