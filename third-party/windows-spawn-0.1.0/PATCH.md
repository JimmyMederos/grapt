# Local patches to windows-spawn 0.1.0

Executable search rejects directory entries before selecting a candidate. The
application and system directories remain available with a cleared environment.
Only an inherited environment searches the parent PATH. A configured environment
searches its effective PATH, including an explicit removal or replacement.

Resolution continues to pass a NUL-terminated UTF-16 buffer to
`GetFileAttributesW`. The search borrows the prepared environment and does
not change the handle transfer or process creation transaction.
