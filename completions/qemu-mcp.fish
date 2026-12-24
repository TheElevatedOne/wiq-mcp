# Print an optspec for argparse to handle cmd's options that are independent of any subcommand.
function __fish_qemu_mcp_global_optspecs
    string join \n vm= json h/help V/version
end

function __fish_qemu_mcp_needs_command
    # Figure out if the current invocation already has a command.
    set -l cmd (commandline -opc)
    set -e cmd[1]
    argparse -s (__fish_qemu_mcp_global_optspecs) -- $cmd 2>/dev/null
    or return
    if set -q argv[1]
        # Also print the command, so this can be used to figure out what it is.
        echo $argv[1]
        return 1
    end
    return 0
end

function __fish_qemu_mcp_using_subcommand
    set -l cmd (__fish_qemu_mcp_needs_command)
    test -z "$cmd"
    and return 1
    contains -- $cmd[1] $argv
end

complete -c qemu-mcp -n "__fish_qemu_mcp_needs_command" -l vm -d 'VM from the config, if there are several' -r
complete -c qemu-mcp -n "__fish_qemu_mcp_needs_command" -l json -d 'Print the answer as JSON'
complete -c qemu-mcp -n "__fish_qemu_mcp_needs_command" -s h -l help -d 'Print help'
complete -c qemu-mcp -n "__fish_qemu_mcp_needs_command" -s V -l version -d 'Print version'
complete -c qemu-mcp -n "__fish_qemu_mcp_needs_command" -f -a "serve" -d 'MCP server on standard input and output. Claude Code starts this'
complete -c qemu-mcp -n "__fish_qemu_mcp_needs_command" -f -a "setup" -d 'Install drivers, guest agent and helper in a Windows guest'
complete -c qemu-mcp -n "__fish_qemu_mcp_needs_command" -f -a "doctor" -d 'Check config, VM and guest, and name what is missing'
complete -c qemu-mcp -n "__fish_qemu_mcp_needs_command" -f -a "vm" -d 'Start, save and inspect the VM'
complete -c qemu-mcp -n "__fish_qemu_mcp_needs_command" -f -a "shot" -d 'Save a screenshot as a file'
complete -c qemu-mcp -n "__fish_qemu_mcp_needs_command" -f -a "run" -d 'Run a command in the guest'
complete -c qemu-mcp -n "__fish_qemu_mcp_needs_command" -f -a "usb" -d 'List, attach and detach USB devices'
complete -c qemu-mcp -n "__fish_qemu_mcp_needs_command" -f -a "capture" -d 'Record USB, network, files and registry, or the screen'
complete -c qemu-mcp -n "__fish_qemu_mcp_needs_command" -f -a "call" -d 'Call any tool with its arguments as JSON'
complete -c qemu-mcp -n "__fish_qemu_mcp_needs_command" -f -a "tools" -d 'List the tools'
complete -c qemu-mcp -n "__fish_qemu_mcp_needs_command" -f -a "config" -d 'Show where the config is, print an example, or check it'
complete -c qemu-mcp -n "__fish_qemu_mcp_needs_command" -f -a "completions" -d 'Print the completions for a shell'
complete -c qemu-mcp -n "__fish_qemu_mcp_needs_command" -f -a "daemon"
complete -c qemu-mcp -n "__fish_qemu_mcp_needs_command" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand serve" -l vm -d 'VM from the config, if there are several' -r
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand serve" -l json -d 'Print the answer as JSON'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand serve" -s h -l help -d 'Print help'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand setup" -l vm -d 'VM from the config, if there are several' -r
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand setup" -l json -d 'Print the answer as JSON'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand setup" -s h -l help -d 'Print help'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand doctor" -l vm -d 'VM from the config, if there are several' -r
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand doctor" -l json -d 'Print the answer as JSON'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand doctor" -s h -l help -d 'Print help'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand vm; and not __fish_seen_subcommand_from start save status help" -l vm -d 'VM from the config, if there are several' -r
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand vm; and not __fish_seen_subcommand_from start save status help" -l json -d 'Print the answer as JSON'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand vm; and not __fish_seen_subcommand_from start save status help" -s h -l help -d 'Print help'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand vm; and not __fish_seen_subcommand_from start save status help" -f -a "start" -d 'Start the VM from its saved state and wait until it can be used'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand vm; and not __fish_seen_subcommand_from start save status help" -f -a "save" -d 'Take USB devices back, save the VM and turn it off'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand vm; and not __fish_seen_subcommand_from start save status help" -f -a "status" -d 'Who uses the VM and what runs in it'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand vm; and not __fish_seen_subcommand_from start save status help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand vm; and __fish_seen_subcommand_from start" -l vm -d 'VM from the config, if there are several' -r
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand vm; and __fish_seen_subcommand_from start" -l json -d 'Print the answer as JSON'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand vm; and __fish_seen_subcommand_from start" -s h -l help -d 'Print help'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand vm; and __fish_seen_subcommand_from save" -l vm -d 'VM from the config, if there are several' -r
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand vm; and __fish_seen_subcommand_from save" -l json -d 'Print the answer as JSON'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand vm; and __fish_seen_subcommand_from save" -s h -l help -d 'Print help'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand vm; and __fish_seen_subcommand_from status" -l vm -d 'VM from the config, if there are several' -r
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand vm; and __fish_seen_subcommand_from status" -l json -d 'Print the answer as JSON'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand vm; and __fish_seen_subcommand_from status" -s h -l help -d 'Print help'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand vm; and __fish_seen_subcommand_from help" -f -a "start" -d 'Start the VM from its saved state and wait until it can be used'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand vm; and __fish_seen_subcommand_from help" -f -a "save" -d 'Take USB devices back, save the VM and turn it off'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand vm; and __fish_seen_subcommand_from help" -f -a "status" -d 'Who uses the VM and what runs in it'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand vm; and __fish_seen_subcommand_from help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand shot" -l vm -d 'VM from the config, if there are several' -r
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand shot" -l json -d 'Print the answer as JSON'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand shot" -s h -l help -d 'Print help'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand run" -l as -d 'Whose rights the command gets' -r -f -a "user\t''
admin\t''
system\t''"
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand run" -l shell -r -f -a "powershell\t''
cmd\t''
sh\t''"
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand run" -l cwd -d 'Folder in the guest' -r
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand run" -l timeout -d 'Seconds until the command continues in the background' -r
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand run" -l vm -d 'VM from the config, if there are several' -r
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand run" -l json -d 'Print the answer as JSON'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand run" -s h -l help -d 'Print help'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand usb; and not __fish_seen_subcommand_from list attach detach help" -l vm -d 'VM from the config, if there are several' -r
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand usb; and not __fish_seen_subcommand_from list attach detach help" -l json -d 'Print the answer as JSON'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand usb; and not __fish_seen_subcommand_from list attach detach help" -s h -l help -d 'Print help'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand usb; and not __fish_seen_subcommand_from list attach detach help" -f -a "list" -d 'Devices of this computer and which of them the config allows'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand usb; and not __fish_seen_subcommand_from list attach detach help" -f -a "attach" -d 'Hand a device to the VM'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand usb; and not __fish_seen_subcommand_from list attach detach help" -f -a "detach" -d 'Take a device back, or all of them'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand usb; and not __fish_seen_subcommand_from list attach detach help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand usb; and __fish_seen_subcommand_from list" -l vm -d 'VM from the config, if there are several' -r
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand usb; and __fish_seen_subcommand_from list" -l json -d 'Print the answer as JSON'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand usb; and __fish_seen_subcommand_from list" -s h -l help -d 'Print help'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand usb; and __fish_seen_subcommand_from attach" -l vm -d 'VM from the config, if there are several' -r
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand usb; and __fish_seen_subcommand_from attach" -l json -d 'Print the answer as JSON'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand usb; and __fish_seen_subcommand_from attach" -s h -l help -d 'Print help'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand usb; and __fish_seen_subcommand_from detach" -l vm -d 'VM from the config, if there are several' -r
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand usb; and __fish_seen_subcommand_from detach" -l json -d 'Print the answer as JSON'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand usb; and __fish_seen_subcommand_from detach" -s h -l help -d 'Print help'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand usb; and __fish_seen_subcommand_from help" -f -a "list" -d 'Devices of this computer and which of them the config allows'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand usb; and __fish_seen_subcommand_from help" -f -a "attach" -d 'Hand a device to the VM'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand usb; and __fish_seen_subcommand_from help" -f -a "detach" -d 'Take a device back, or all of them'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand usb; and __fish_seen_subcommand_from help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand capture; and not __fish_seen_subcommand_from start mark stop list help" -l vm -d 'VM from the config, if there are several' -r
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand capture; and not __fish_seen_subcommand_from start mark stop list help" -l json -d 'Print the answer as JSON'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand capture; and not __fish_seen_subcommand_from start mark stop list help" -s h -l help -d 'Print help'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand capture; and not __fish_seen_subcommand_from start mark stop list help" -f -a "start"
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand capture; and not __fish_seen_subcommand_from start mark stop list help" -f -a "mark" -d 'Write a label into the running captures'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand capture; and not __fish_seen_subcommand_from start mark stop list help" -f -a "stop" -d 'End one capture, or all of them, and copy the files'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand capture; and not __fish_seen_subcommand_from start mark stop list help" -f -a "list"
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand capture; and not __fish_seen_subcommand_from start mark stop list help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand capture; and __fish_seen_subcommand_from start" -l name -d 'Name of the files' -r
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand capture; and __fish_seen_subcommand_from start" -l folder -d 'Folder for the files' -r
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand capture; and __fish_seen_subcommand_from start" -l vm -d 'VM from the config, if there are several' -r
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand capture; and __fish_seen_subcommand_from start" -l json -d 'Print the answer as JSON'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand capture; and __fish_seen_subcommand_from start" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand capture; and __fish_seen_subcommand_from mark" -l vm -d 'VM from the config, if there are several' -r
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand capture; and __fish_seen_subcommand_from mark" -l json -d 'Print the answer as JSON'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand capture; and __fish_seen_subcommand_from mark" -s h -l help -d 'Print help'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand capture; and __fish_seen_subcommand_from stop" -l vm -d 'VM from the config, if there are several' -r
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand capture; and __fish_seen_subcommand_from stop" -l json -d 'Print the answer as JSON'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand capture; and __fish_seen_subcommand_from stop" -s h -l help -d 'Print help'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand capture; and __fish_seen_subcommand_from list" -l vm -d 'VM from the config, if there are several' -r
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand capture; and __fish_seen_subcommand_from list" -l json -d 'Print the answer as JSON'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand capture; and __fish_seen_subcommand_from list" -s h -l help -d 'Print help'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand capture; and __fish_seen_subcommand_from help" -f -a "start"
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand capture; and __fish_seen_subcommand_from help" -f -a "mark" -d 'Write a label into the running captures'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand capture; and __fish_seen_subcommand_from help" -f -a "stop" -d 'End one capture, or all of them, and copy the files'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand capture; and __fish_seen_subcommand_from help" -f -a "list"
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand capture; and __fish_seen_subcommand_from help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand call" -l vm -d 'VM from the config, if there are several' -r
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand call" -l json -d 'Print the answer as JSON'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand call" -s h -l help -d 'Print help'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand tools" -l vm -d 'VM from the config, if there are several' -r
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand tools" -l json -d 'Print the answer as JSON'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand tools" -s h -l help -d 'Print help'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand config" -l vm -d 'VM from the config, if there are several' -r
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand config" -l json -d 'Print the answer as JSON'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand config" -s h -l help -d 'Print help'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand completions" -l vm -d 'VM from the config, if there are several' -r
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand completions" -l json -d 'Print the answer as JSON'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand completions" -s h -l help -d 'Print help'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand daemon" -l vm -d 'VM from the config, if there are several' -r
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand daemon" -l json -d 'Print the answer as JSON'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand daemon" -s h -l help -d 'Print help'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand help; and not __fish_seen_subcommand_from serve setup doctor vm shot run usb capture call tools config completions daemon help" -f -a "serve" -d 'MCP server on standard input and output. Claude Code starts this'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand help; and not __fish_seen_subcommand_from serve setup doctor vm shot run usb capture call tools config completions daemon help" -f -a "setup" -d 'Install drivers, guest agent and helper in a Windows guest'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand help; and not __fish_seen_subcommand_from serve setup doctor vm shot run usb capture call tools config completions daemon help" -f -a "doctor" -d 'Check config, VM and guest, and name what is missing'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand help; and not __fish_seen_subcommand_from serve setup doctor vm shot run usb capture call tools config completions daemon help" -f -a "vm" -d 'Start, save and inspect the VM'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand help; and not __fish_seen_subcommand_from serve setup doctor vm shot run usb capture call tools config completions daemon help" -f -a "shot" -d 'Save a screenshot as a file'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand help; and not __fish_seen_subcommand_from serve setup doctor vm shot run usb capture call tools config completions daemon help" -f -a "run" -d 'Run a command in the guest'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand help; and not __fish_seen_subcommand_from serve setup doctor vm shot run usb capture call tools config completions daemon help" -f -a "usb" -d 'List, attach and detach USB devices'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand help; and not __fish_seen_subcommand_from serve setup doctor vm shot run usb capture call tools config completions daemon help" -f -a "capture" -d 'Record USB, network, files and registry, or the screen'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand help; and not __fish_seen_subcommand_from serve setup doctor vm shot run usb capture call tools config completions daemon help" -f -a "call" -d 'Call any tool with its arguments as JSON'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand help; and not __fish_seen_subcommand_from serve setup doctor vm shot run usb capture call tools config completions daemon help" -f -a "tools" -d 'List the tools'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand help; and not __fish_seen_subcommand_from serve setup doctor vm shot run usb capture call tools config completions daemon help" -f -a "config" -d 'Show where the config is, print an example, or check it'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand help; and not __fish_seen_subcommand_from serve setup doctor vm shot run usb capture call tools config completions daemon help" -f -a "completions" -d 'Print the completions for a shell'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand help; and not __fish_seen_subcommand_from serve setup doctor vm shot run usb capture call tools config completions daemon help" -f -a "daemon"
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand help; and not __fish_seen_subcommand_from serve setup doctor vm shot run usb capture call tools config completions daemon help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand help; and __fish_seen_subcommand_from vm" -f -a "start" -d 'Start the VM from its saved state and wait until it can be used'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand help; and __fish_seen_subcommand_from vm" -f -a "save" -d 'Take USB devices back, save the VM and turn it off'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand help; and __fish_seen_subcommand_from vm" -f -a "status" -d 'Who uses the VM and what runs in it'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand help; and __fish_seen_subcommand_from usb" -f -a "list" -d 'Devices of this computer and which of them the config allows'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand help; and __fish_seen_subcommand_from usb" -f -a "attach" -d 'Hand a device to the VM'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand help; and __fish_seen_subcommand_from usb" -f -a "detach" -d 'Take a device back, or all of them'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand help; and __fish_seen_subcommand_from capture" -f -a "start"
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand help; and __fish_seen_subcommand_from capture" -f -a "mark" -d 'Write a label into the running captures'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand help; and __fish_seen_subcommand_from capture" -f -a "stop" -d 'End one capture, or all of them, and copy the files'
complete -c qemu-mcp -n "__fish_qemu_mcp_using_subcommand help; and __fish_seen_subcommand_from capture" -f -a "list"
