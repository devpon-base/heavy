# Security

Report a vulnerability through [a private security advisory](https://github.com/devpon-base/heavy/security/advisories/new). Please do not open a public issue for it.

## What to expect of heavy

`heavy` runs the command you give it as you, with your permissions. It is a queue and not a sandbox.

- It opens no network connection.
- It creates its state directory for the current user only (mode 0700).
- The log holds the name of the program, a hash of the command and the name of the directory. It holds no arguments, because those can contain a password. The holder text of a running job, which `heavy --status` prints, does show the command line, as `ps` does.
- The locks are advisory. Any process of the same user can take a slot or delete the state.
