# Answer allowing use of a local credential for one hour.
local_secret_allow_hour = Allow for an hour

# Answer allowing use of a local credential for the stated number of hours.
local_secret_allow_hours = Allow for { $hours } hour

# Answer allowing use of a local credential once.
local_secret_allow_once = Allow once

# Answer allowing use of a local credential for the current session.
local_secret_allow_session = Allow until this chat ends

# Label for the command that needs local credentials.
local_secret_command = Command

# Answer declining use of a local credential.
local_secret_decline = Decline

# Label for the Fonso's description of what sudo will do.
local_secret_expects = What the Fonso expects to happen

# Label for the folder where the command runs.
local_secret_folder = Folder

# Question asking to use saved credentials to fetch from a git repository.
local_secret_git_fetch_prompt = Let Git download from { $repository } with your saved sign-in?

# Title asking to allow a git fetch.
local_secret_git_fetch_title = Allow downloading with Git?

# Label for the fact explaining how saved git sign-in is used.
local_secret_git_how = How it works

# Question asking to use saved credentials to push to a git repository.
local_secret_git_push_prompt = Let Git upload changes to { $repository } with your saved sign-in?

# Title asking to allow a git push.
local_secret_git_push_title = Allow uploading changes with Git?

# Fact explaining which host receives the saved git sign-in and that git never sees the token.
local_secret_git_token = Git itself never sees your sign-in. The Agent Foundational Toolkit adds it only to requests to { $host }.

# Label for the Fonso's own explanation of the command.
local_secret_purpose = The Fonso says

# Answer sending the typed password or passphrase for this command.
local_secret_send = Send

# Label for the fact explaining the access an ssh login gives.
local_secret_ssh_allows = What a yes allows

# Label of the passphrase input for a key file.
local_secret_ssh_passphrase = Password of the SSH key { $file }

# Explains custody of the passphrase and the shell access that an ssh login gives.
local_secret_ssh_passphrase_prompt = The Agent Foundational Toolkit gets the password and unlocks the SSH key with it. Neither the Fonso nor the SSH program ever sees it. After logging in, the Fonso can run any command on { $host } as { $user }.

# Title asking for the passphrase to a key used for an ssh login.
local_secret_ssh_passphrase_title = Type the password of the SSH key { $file } to log in to { $user }@{ $host }?

# Question asking to use an ssh key to log in as the named user at the named host.
local_secret_ssh_prompt = Log in to { $user }@{ $host } with your SSH key?

# Fact explaining that ssh gives the Fonso a shell on a host as a user.
local_secret_ssh_shell = After logging in, the Fonso can run any command on { $host } as { $user }.

# Title asking to allow an ssh login.
local_secret_ssh_title = Allow logging in with SSH?

# Label of the password input for a sudo user on a computer.
local_secret_sudo_password = Password for { $user } on { $computer }

# Warning shown when asking for a sudo password.
local_secret_sudo_prompt = Runs as the administrator and outside the sandbox, with full access to the whole computer. The password is used for this command only, and the Fonso never sees it.

# Title asking for a one-use sudo password on a computer.
local_secret_sudo_title = Type the password to run a command as the administrator on { $computer }?
sudo_consent_title = Run a command as the administrator on { $computer }?
sudo_consent_full_access = The command gets full access to the whole computer.
sudo_consent_fingerprint = The command gets full access to the whole computer. After your yes, your Mac asks for your fingerprint or password there.
sudo_consent_run_once = Run once
sudo_consent_dont_run = Don't run

# Label introducing the Fonso's claim about whether sudo can be undone.
local_secret_undoable = Can it be undone, according to the Fonso?

# The Fonso says the command cannot be undone.
local_secret_undoable_no = No

# The Fonso does not know whether the command can be undone.
local_secret_undoable_unknown = The Fonso doesn't know

# The Fonso says the command can be undone.
local_secret_undoable_yes = Yes

# First line of the note under the command on a sandbox escape card for one program.
only_this_program_runs_outside = Only this program runs outside the sandbox. The rest of the command stays inside.

# Reason for permission to run a shell command.
permission_bash = This command needs your permission.

# Instructions for allowing a program to read a folder in macOS System Settings.
permission_macos_steps = In System Settings → Privacy & Security → Files and Folders, allow { $program } to access this folder. Then try again.

# Reason for permission to read one file.
permission_read_file = Covers reading this file only.

# Reason for permission to read a folder tree.
permission_read_tree = Covers reading everything in this folder and the folders in it. Places that are always closed, such as saved logins, stay closed.

# Reason for a Fonso on another computer to read a folder.
permission_remote_read = { $agent } on { $computer } wants to read files in { $folder }.

# Reason for a Fonso on another computer to read and edit a folder.
permission_remote_write = { $agent } on { $computer } wants to read and edit files in { $folder }.

# Reason for permission to read and change one file.
permission_write_file = Covers reading and changing this file only.

# Reason for permission to read and change a folder tree.
permission_write_tree = Covers reading and changing everything in this folder and the folders in it. Places that are always closed, such as saved logins, stay closed.

# Warning in the note under the command on a sandbox escape card for a program with all of the person's login privileges.
program_door_can_change_whole_login = "{ $program }" can change everything that your login can change.

# Warning in the note under the command on a sandbox escape card for a program that can open any folder.
program_door_can_open_any_folder = "{ $program }" can open any folder on this computer for a command.

# Last line of the note on a sandbox escape card when a previously allowed program has changed.
program_door_pin_changed = "{ $program }" has changed since you allowed it.

# Warning in the note under the command on a sandbox escape card for a program that can run project code.
program_door_runs_project_code = "{ $program }" runs files from this project. With "Always allow", a Fonso can run anything outside the sandbox through it.

# Warning in the note under the command on a sandbox escape card for a program that can run project code, when the card does not offer to allow it always.
program_door_runs_project_files = "{ $program }" runs files from this project.

# Note below an outside-the-sandbox command when a Fonso could change a program it might start.
sandbox_escape_agent_writable = You're asked each time, because a Fonso could change a program that this command may start.
