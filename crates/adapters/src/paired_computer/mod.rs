//! Paired computers (ACC-14): the wire protocol, the live socket
//! hub of one API process, the internal forwarding between
//! processes, and the client API and worker share to reach a
//! person's computer.
//! TS sources: packages/adapters/src/computers/host/
//! (user-device-gateway.ts, user-device-protocol.ts,
//! host-computer-protocol.ts), devices/transport/
//! desktop-forwarding.ts, devices/registry/
//! paired-device-socket-records.ts (the store port lives in
//! rakazo-db).

pub mod client;
pub mod egress_relay;
pub mod egress_ticket;
pub mod forward;
pub mod hub;
pub mod protocol;

pub use client::{
    ClientError, ConnectedDevice, DeviceSummary, PairedComputers, RequestFuture,
    RequestStream, UserDeviceGateway, ValueStream,
};
pub use egress_relay::{
    BrowseBegin, ByteHalves, ByteSocketReader, ByteSocketWriter, EgressAuthorizer, EgressClock,
    EgressRelay, INTERNAL_PATH, SystemClock, TunnelStart, tungstenite_halves,
};
pub use egress_ticket::{
    BrowserEgressGrant, BrowserEgressRoute, BrowserEgressTicket, DesktopEgressTicket,
    MAX_EGRESS_MESSAGE_BYTES, Tickets,
};
pub use forward::{
    BAD_ORIGIN_MESSAGE, DISCONNECT_PATH, DesktopForwarder, DisconnectBody, FORWARD_FAILED_MESSAGE,
    FORWARD_PATH, ForwardBody, ForwardStream, InterfaceAddr, database_host, forward_secret,
    internal_address, ndjson_lines, route_source_address, system_interfaces, valid_forward_secret,
    validate_forward_origin,
};
pub use hub::{
    ABORTED_MESSAGE, AuthenticatedDevice, ConnectionRow, DISCONNECTED_MESSAGE, DeviceHub,
    DeviceRef, DeviceSession, DeviceStore, FrameStream, FramesError, LiveComputerRow,
    OFFLINE_MESSAGE, OfflineError, ReleaseRow, RouteRow, SocketEvent, SocketReader, SocketWriter,
    UserDeviceRoute,
};
pub use protocol::{
    BaseFields, ConsentProof, Directories, DirectoryParent, FileBody, HostComputerRequest,
    MAX_BYTES, MAX_FILE_BYTES, MAX_MESSAGE_BYTES, REVOKED_HEADER, RevokeReason, ScreenAction,
    ServerMessage, TRANSFER_MAX_FILE_BYTES, classify_frame, client_frame, file_too_large_limit,
    file_too_large_message, frame_is_terminal,
};
