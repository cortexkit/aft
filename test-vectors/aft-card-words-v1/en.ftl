# Answer allowing use of a local credential for the stated number of hours.
local_secret_allow_hours = Allow for { $hours } hour

# Answer allowing use of a local credential once.
local_secret_allow_once = Allow once

# Answer allowing use of a local credential for the current session.
local_secret_allow_session = Allow for this session

# Label for the command that needs local credentials.
local_secret_command = Command

# Answer declining use of a local credential.
local_secret_decline = Decline

# Label for the Fonso's description of what sudo will do.
local_secret_expects = The Fonso expects

# Label for the folder where the command runs.
local_secret_folder = Folder

# Question asking to use saved credentials to fetch from a git repository.
local_secret_git_fetch_prompt = Let git fetch from { $repository } with your saved credentials?

# Title asking to allow a git fetch.
local_secret_git_fetch_title = Allow git fetch

# Label for the fact explaining how saved git sign-in is used.
local_secret_git_how = How it works

# Question asking to use saved credentials to push to a git repository.
local_secret_git_push_prompt = Let git push to { $repository } with your saved credentials?

# Title asking to allow a git push.
local_secret_git_push_title = Allow git push

# Fact explaining which host receives the saved git sign-in and that git never sees the token.
local_secret_git_token = Git never sees the token. AFT adds your saved sign-in only to requests to { $host }.

# Label for the Fonso's own explanation of the command.
local_secret_purpose = The Fonso says

# Answer sending the typed password or passphrase for this command.
local_secret_send = Send

# Label for the fact explaining the access an ssh login gives.
local_secret_ssh_allows = What it allows

# Label of the passphrase input for a key file.
local_secret_ssh_passphrase = Passphrase for key { $file }

# Explains custody of the passphrase and the shell access that an ssh login gives.
local_secret_ssh_passphrase_prompt = AFT unlocks the key itself; ssh never sees the passphrase. A login gives the Fonso a shell on { $host } as { $user }.

# Title asking for the passphrase to a key used for an ssh login.
local_secret_ssh_passphrase_title = Type the passphrase for { $file } to log in to { $user }@{ $host }?

# Question asking to use an ssh key to log in as the named user at the named host.
local_secret_ssh_prompt = Use your ssh key to log in to { $user }@{ $host }?

# Fact explaining that ssh gives the Fonso a shell on a host as a user.
local_secret_ssh_shell = A login gives the Fonso a shell on { $host } as { $user }.

# Title asking to allow an ssh login.
local_secret_ssh_title = Allow ssh login

# Label of the password input for a sudo user on a computer.
local_secret_sudo_password = Password for { $user } on { $computer }

# Warning shown when asking for a sudo password.
local_secret_sudo_prompt = Runs as root, outside AFT's sandbox.

# Title asking for a one-use sudo password on a computer.
local_secret_sudo_title = Type the password for sudo on { $computer }?

# Label introducing the Fonso's claim about whether sudo can be undone.
local_secret_undoable = The Fonso says it can be undone

# The Fonso says the command cannot be undone.
local_secret_undoable_no = no

# The Fonso does not know whether the command can be undone.
local_secret_undoable_unknown = unknown

# The Fonso says the command can be undone.
local_secret_undoable_yes = yes

# Reason for permission to run a shell command.
permission_bash = bash command requires permission

# Instructions for allowing a program to read a folder in macOS System Settings.
permission_macos_steps = System Settings → Privacy & Security → Files and Folders: allow { $program } access to this folder, then retry.

# Reason for permission to read one file.
permission_read_file = Covers reading this file only.

# Reason for permission to read a folder tree.
permission_read_tree = Covers reading everything in this folder, except places that are always closed, such as saved logins.

# Reason for a Fonso on another computer to read a folder.
permission_remote_read = { $agent } on { $computer } wants to read files in { $folder }.

# Reason for a Fonso on another computer to read and edit a folder.
permission_remote_write = { $agent } on { $computer } wants to read and edit files in { $folder }.

# Reason for permission to read and change one file.
permission_write_file = Covers reading and changing this file only.

# Reason for permission to read and change a folder tree.
permission_write_tree = Covers reading and changing everything in this folder, except places that are always closed, such as saved logins.
