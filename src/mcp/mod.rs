pub mod ipc;
pub mod server;
pub mod tools;

pub use ipc::{
    default_socket_path, try_forward_open_tabs, IpcCallError, IpcClient, IpcRequest, IpcResponse,
    IpcServer,
};
pub use server::{
    run_stdio_server, run_stdio_server_with_handler, McpTransportMode, MCP_PROTOCOL_VERSION,
};
pub use tools::{execute_tool_on_doc, tool_definitions_json};
