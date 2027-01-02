use core::{
    cell::{Cell, UnsafeCell},
    ptr,
    sync::atomic::AtomicBool,
};

use crate::{
    AutoEnable, BoxedIrqHandler, ConcurrentBoxedIrqHandler, IrqContext, IrqExecution, IrqPlacement,
    IrqRequest, IrqReturn, IrqScope, types::IrqHandler,
};

pub(crate) enum ActionHandler {
    NonReentrant(UnsafeCell<BoxedIrqHandler>),
    Concurrent(ConcurrentBoxedIrqHandler),
}

pub(crate) struct Action {
    pub(crate) id: u64,
    pub(crate) handler: ActionHandler,
    pub(crate) scope: IrqScope,
    // Only the registry metadata lock may access the policy. Dispatch reads
    // the enabled and detached flags, never this cell.
    pub(crate) placement: Cell<IrqPlacement>,
    // Metadata lock only. A terminal owner handed its failed release back
    // to the registry. Dispatch still observes the ordinary action flags.
    pub(crate) retirement_pending: Cell<bool>,
    pub(crate) execution: IrqExecution,
    pub(crate) enabled: AtomicBool,
    pub(crate) detached: AtomicBool,
    pub(crate) running: AtomicBool,
    pub(crate) next: *mut Action,
}

// The registry owns the intrusive list. Dispatch may read its immutable
// links and atomic flags while a registration change holds the metadata lock.
// Mutation of the links themselves requires zero in-flight readers.
impl Action {
    pub(crate) fn new(id: u64, request: &mut IrqRequest) -> Self {
        let handler = match request
            .handler
            .take()
            .expect("IRQ handler was already consumed")
        {
            IrqHandler::NonReentrant(handler) => {
                ActionHandler::NonReentrant(UnsafeCell::new(handler))
            }
            IrqHandler::Concurrent(handler) => ActionHandler::Concurrent(handler),
        };
        Self {
            id,
            handler,
            scope: request.scope,
            placement: Cell::new(request.placement),
            retirement_pending: Cell::new(false),
            execution: request.execution,
            enabled: AtomicBool::new(request.auto_enable == AutoEnable::Yes),
            detached: AtomicBool::new(false),
            running: AtomicBool::new(false),
            next: ptr::null_mut(),
        }
    }

    pub(crate) fn call(&self, ctx: IrqContext) -> IrqReturn {
        match &self.handler {
            ActionHandler::NonReentrant(handler) => {
                // SAFETY: dispatch holds the exclusive ActionRunGuard for
                // this FnMut and the dispatch reservation pins its storage.
                let handler = unsafe { &mut *handler.get() };
                handler(ctx)
            }
            ActionHandler::Concurrent(handler) => handler(ctx),
        }
    }
}
