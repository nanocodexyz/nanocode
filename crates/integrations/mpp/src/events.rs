use std::sync::Arc;

use nanocode_http::Url;
use nanocode_sync::Atom;

use super::protocol::{Challenge, Receipt};

#[derive(Debug, Clone)]
pub struct PaymentResponse {
    pub challenge: Challenge,
    pub url: Url,
    pub receipt: Option<Receipt>,
    pub amount: Option<u128>,
    pub funding_currency: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Deposit {
    pub url: Url,
    pub channel_id: String,
    pub currency: Option<String>,
    pub amount: u128,
    pub deposit: u128,
    pub opened: bool,
}

#[derive(Debug, Clone)]
pub struct PaymentUpdate {
    pub url: Url,
    pub change: i128,
}

type Handlers<T> = Atom<Vec<Arc<dyn Fn(&T) + Send + Sync>>>;

#[derive(Default)]
struct Listeners {
    responses: Handlers<PaymentResponse>,
    deposits: Handlers<Deposit>,
    updates: Handlers<PaymentUpdate>,
}

#[derive(Clone, Default)]
pub struct Events(Arc<Listeners>);

fn emit<T>(handlers: &Handlers<T>, event: &T) {
    for handler in handlers.get().iter() {
        handler(event);
    }
}

fn push<T>(handlers: &Handlers<T>, handler: impl Fn(&T) + Send + Sync + 'static) {
    let handler: Arc<dyn Fn(&T) + Send + Sync> = Arc::new(handler);
    handlers.update(|list| list.push(handler.clone()));
}

impl Events {
    pub fn on_payment_response(&self, handler: impl Fn(&PaymentResponse) + Send + Sync + 'static) {
        push(&self.0.responses, handler);
    }

    pub fn on_deposit(&self, handler: impl Fn(&Deposit) + Send + Sync + 'static) {
        push(&self.0.deposits, handler);
    }

    pub fn on_payment_update(&self, handler: impl Fn(&PaymentUpdate) + Send + Sync + 'static) {
        push(&self.0.updates, handler);
    }

    pub(crate) fn payment_response(&self, event: &PaymentResponse) {
        emit(&self.0.responses, event);
    }

    pub(crate) fn deposit(&self, event: &Deposit) {
        emit(&self.0.deposits, event);
    }

    pub(crate) fn payment_update(&self, event: &PaymentUpdate) {
        emit(&self.0.updates, event);
    }
}
