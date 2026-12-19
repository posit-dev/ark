/*
 * control_handler.rs
 *
 * Copyright (C) 2022 Posit Software, PBC. All rights reserved.
 *
 */

use crate::wire::debug_reply::DebugReply;
use crate::wire::debug_request::DebugRequest;
use crate::wire::exception::Exception;
use crate::wire::interrupt_reply::InterruptReply;
use crate::wire::originator::Originator;
use crate::wire::shutdown_reply::ShutdownReply;
use crate::wire::shutdown_request::ShutdownRequest;
use crate::wire::suspend::RestoreReply;
use crate::wire::suspend::RestoreRequest;
use crate::wire::suspend::SuspendReply;
use crate::wire::suspend::SuspendRequest;

pub trait ControlHandler: Send {
    /// Handles a request to shut down the kernel. This message is forwarded
    /// from the Control socket.
    ///
    /// https://jupyter-client.readthedocs.io/en/stable/messaging.html#kernel-shutdown
    fn handle_shutdown_request(&self, msg: &ShutdownRequest) -> Result<ShutdownReply, Exception>;

    /// Handles a request to interrupt the kernel. This message is forwarded
    /// from the Control socket.
    ///
    /// https://jupyter-client.readthedocs.io/en/stable/messaging.html#kernel-interrupt
    fn handle_interrupt_request(&self) -> Result<InterruptReply, Exception>;

    /// Handles a debug request forwarded from the Control socket.
    /// The request and reply contents are opaque DAP messages.
    ///
    /// https://jupyter-client.readthedocs.io/en/latest/messaging.html#debug-request
    fn handle_debug_request(&self, msg: &DebugRequest) -> Result<DebugReply, Exception>;

    /// Handles a `suspend_request`. Must reply promptly; long work is
    /// reported on IOPub parented to `originator.header`.
    fn handle_suspend_request(
        &self,
        _originator: Originator,
        _msg: &SuspendRequest,
    ) -> Result<SuspendReply, Exception> {
        Ok(SuspendReply::error("unsupported"))
    }

    /// Handles a `restore_request`. Like `handle_suspend_request()`, progress
    /// is reported on IOPub parented to `originator.header`.
    fn handle_restore_request(
        &self,
        _originator: Originator,
        _msg: &RestoreRequest,
    ) -> Result<RestoreReply, Exception> {
        Ok(RestoreReply::error("unsupported"))
    }
}
