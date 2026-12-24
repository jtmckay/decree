decree: durable state-machine workflows from plain files.

A message says what to do, a machine says in what order, scripts do the work.

Install or update:
       curl -fsSL https://raw.githubusercontent.com/jtmckay/decree/main/install.sh | sh

1. Set up a project:
       decree init

2. Write a machine and its script, both working as they are:
       decree new hello

3. Run it, then edit it and run it again:
       decree run hello "Say hi"

4. Or queue a message, as a program does, and run the queue:
       `.decree/inbox/hello.md`

5. Some more commands:
       decree check          validate machines
       decree graph          create mermaid charts
       decree daemon --once  process the queue, then exit: use it while you build
       decree daemon         keep running, with cron: once the system is built
       decree status         what ran, and what needs you
       decree tail           follow runs' output as they go
       decree list           official plugins, for whole jobs: decree install <name>
       decree help           or https://github.com/jtmckay/decree#readme
