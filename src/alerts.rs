//! An example of your own code: it tells of every fill. With ALWAYS_ON it does so when no app is open too. Change `notify` to send it where you want it.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, PoisonError};

use traderspost::models::Order;
use traderspost::streaming::{Fill, Message, SnapshotData, StreamContext};
use traderspost_relay::Person;

/// Where an alert goes. Here it is only printed. A mail, a text message or a chat goes in its place.
pub async fn notify(_who: &Person, alert: &str) {
    println!("{alert}");
}

/// Finds what is worth an alert.
#[derive(Default)]
pub struct Alerts(Mutex<Known>);

#[derive(Default)]
struct Known {
    /// How much of each order was filled when it was last heard of.
    filled: HashMap<String, String>,
    /// The accounts whose orders were heard of before.
    accounts: HashSet<String>,
}

impl Alerts {
    /// The alerts for a message to a person, by the id of their account.
    pub fn of(&self, person: &str, message: &Message) -> Vec<String> {
        match message {
            Message::Order(message) => {
                let account = key_of(person, &message.context);

                self.changed(&account, &message.data.order, message.data.fill.as_ref())
            }
            Message::Snapshot(message) => match &message.data {
                SnapshotData::Orders(orders) => {
                    self.snapshot(&key_of(person, &message.context), orders, message.part == message.parts)
                }
                _ => Vec::new(),
            },
            _ => Vec::new(),
        }
    }

    fn changed(&self, account: &str, order: &Order, fill: Option<&Fill>) -> Vec<String> {
        if !self.known().is_news(account, order) {
            return Vec::new();
        }
        let text = fill.map(|fill| {
            let (side, quantity, symbol, price) = (&order.side, &fill.quantity, &order.symbol, &fill.price);

            format!("Filled: {side} {quantity} {symbol} at {price}.")
        });

        vec![text.unwrap_or_else(|| describe(order))]
    }

    /// The first one says what was there before. A later one comes after an interruption, and tells what was missed.
    fn snapshot(&self, account: &str, orders: &[Order], is_last_part: bool) -> Vec<String> {
        let mut known = self.known();
        let missed = known.accounts.contains(account);
        if is_last_part {
            known.accounts.insert(account.to_owned());
        }
        let news = orders.iter().filter(|order| known.is_news(account, order));
        let news: Vec<_> = news.map(describe).collect();

        if missed { news } else { Vec::new() }
    }

    fn known(&self) -> MutexGuard<'_, Known> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Known {
    /// Whether more of the order is filled than was known.
    fn is_news(&mut self, account: &str, order: &Order) -> bool {
        let Some(id) = &order.id else {
            return false;
        };
        let now = &order.filled_quantity;
        let before = self.filled.insert(format!("{account} {id}"), now.clone());

        before.as_ref() != Some(now) && !now.trim_matches(['0', '.']).is_empty()
    }
}

fn key_of(person: &str, account: &StreamContext) -> String {
    let id = account.connection_account_id.as_deref().unwrap_or_default();
    let mode = account.mode.as_ref().map(ToString::to_string).unwrap_or_default();

    format!("{person} {id} {mode}")
}

fn describe(order: &Order) -> String {
    let price = order.average_fill_price.as_ref().map(|price| format!(" at {price}"));
    let Order {
        side,
        filled_quantity,
        symbol,
        ..
    } = order;

    format!(
        "Filled: {side} {filled_quantity} {symbol}{}.",
        price.unwrap_or_default()
    )
}

#[cfg(test)]
mod tests {
    use serde_json::{from_value, json};
    use traderspost::models::OrderSide;

    use super::*;

    fn order(id: &str, filled: &str) -> Order {
        Order {
            id: Some(id.to_owned()),
            symbol: "AAPL".to_owned(),
            side: OrderSide::Buy,
            filled_quantity: filled.to_owned(),
            average_fill_price: Some("200".to_owned()),
            ..Order::default()
        }
    }

    #[test]
    fn a_fill_is_told_once_also_when_it_was_missed() {
        let alerts = Alerts::default();
        let fill: Fill = from_value(json!({ "quantity": "3", "price": "199" })).unwrap();
        let told = [
            alerts.snapshot("one", &[order("before", "5"), order("works", "0")], true),
            alerts.changed("one", &order("works", "0"), None),
            alerts.changed("one", &order("works", "3"), Some(&fill)),
            alerts.changed("one", &order("works", "3"), None), // the same once more
            alerts.snapshot("one", &[order("before", "5"), order("works", "10")], true),
            alerts.snapshot("one", &[order("before", "5"), order("works", "10")], true),
        ];
        assert_eq!(
            told.concat(),
            ["Filled: buy 3 AAPL at 199.", "Filled: buy 10 AAPL at 200."]
        );
    }
}
