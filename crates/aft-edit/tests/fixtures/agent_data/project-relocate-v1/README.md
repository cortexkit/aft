# Project relocation history

`enumerate.json` captures the `project.enumerate` reply after moving one project
between two invented paths. Agents and Projects supplied it from entorhinal's
`project-relocate-v1` tag (commit `c611ea99`). Entorhinal 0.1.187 introduced the
`project-relocate-root/v1` capability. The root record lists replaced canonical
paths oldest first and omits the list when there are none. Older providers
cannot relocate roots.
