//! Runs the real program: the MCP server with raw JSON-RPC, the command line, and the daemon
//! behind both. The virtual machine is the one of libvirt's test driver.

mod command_line;
mod daemon;
mod mcp;
mod world;
