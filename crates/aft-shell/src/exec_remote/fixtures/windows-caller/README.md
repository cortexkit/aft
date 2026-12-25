# A caller on Windows

What a program on Windows sends to `ck-motor` with `exec.run`, and every record
it receives. All names are made up. Each sample has a readable `.json`, its
RFC 8785 form as `.jcs`, and the SHA-256 of the `.jcs` bytes as `.sha256`.

- `run`: a Linux build of `C:\Users\Ana\shop`. The request writes the same folder
  once with and once without `\\?\`; `ck-motor` treats both alike. The output
  names the real folder with forward slashes, `started` has no `path_mapping`,
  and the returned file has the path from the request.
- `refused-network-folder`: a checkout on a network share is refused before
  anything is uploaded.

The test `recorded_samples_of_a_windows_caller_are_current`
(`crates/motor-module/src/agent_route_tests.rs`) makes the records with the code
that translates paths and compares them with these files. To write them again:

```sh
MOTOR_RECORD_WINDOWS_CALLER=1 cargo test -p motor-module recorded_samples_of_a_windows_caller
```
