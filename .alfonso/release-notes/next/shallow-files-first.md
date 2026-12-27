When `glob` or `grep` has to search without an index, it checks files directly in the requested folder before descending, so a walk that stops early is less likely to miss them.
