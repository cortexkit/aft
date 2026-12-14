| Code | Condition | Caller action |
| --- | --- | --- |
| `busy` | Boot recovery is still running. | Retry after boot recovery. |
| `restore_recovery_pending` | Restore recovery needs operator action. | Stop until the operator repairs the restore and restarts Engram. Check health for affected run IDs and follow the [restore recovery instructions](RESTORE_CONTRACT.md#restore-install-and-recovery). |
