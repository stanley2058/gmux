use regex::Regex;

use crate::api::schema::{
    ErrorBody, ErrorResponse, EventKind, Method, PaneOutputMatchedEvent, Request, Subscription,
    SubscriptionEventData, SubscriptionEventEnvelope, SubscriptionEventKind,
};
use crate::api::server::{dispatch_to_app_with_timeout, APP_RESPONSE_TIMEOUT};
use crate::api::{ApiRequestSender, EventHub};

pub(super) fn output_match_read_source(
    source: &crate::api::schema::ReadSource,
) -> crate::api::schema::ReadSource {
    match source {
        crate::api::schema::ReadSource::Recent => crate::api::schema::ReadSource::RecentUnwrapped,
        other => *other,
    }
}

pub(super) fn match_output(
    text: &str,
    matcher: &crate::api::schema::OutputMatch,
    regex: Option<&Regex>,
) -> Option<String> {
    match matcher {
        crate::api::schema::OutputMatch::Substring { value } => text
            .lines()
            .find(|line| line.contains(value))
            .map(|line| line.to_string()),
        crate::api::schema::OutputMatch::Regex { .. } => regex.and_then(|re| {
            text.lines()
                .find(|line| re.is_match(line))
                .map(|line| line.to_string())
        }),
    }
}

pub(super) struct ActiveOutputMatchedSubscription {
    pane_id: String,
    source: crate::api::schema::ReadSource,
    lines: Option<u32>,
    matcher: crate::api::schema::OutputMatch,
    regex: Option<Regex>,
    strip_ansi: bool,
    currently_matching: bool,
    request_prefix: String,
}

/// Everything one connection subscribed to.
pub(super) struct ActiveSubscriptions {
    event_kinds: Vec<EventKind>,
    last_sequence: u64,
    output_matches: Vec<ActiveOutputMatchedSubscription>,
}

impl ActiveSubscriptions {
    pub(super) fn new(
        subscriptions: Vec<Subscription>,
        request_id: &str,
        api_tx: &ApiRequestSender,
    ) -> Result<Self, ErrorResponse> {
        let mut active = Self {
            event_kinds: Vec::new(),
            last_sequence: 0,
            output_matches: Vec::new(),
        };
        for (index, subscription) in subscriptions.into_iter().enumerate() {
            active.add(subscription, request_id, index, api_tx)?;
        }
        Ok(active)
    }

    fn add(
        &mut self,
        subscription: Subscription,
        request_id: &str,
        index: usize,
        api_tx: &ApiRequestSender,
    ) -> Result<(), ErrorResponse> {
        match subscription {
            Subscription::TabCreated {} => self.event_kinds.push(EventKind::TabCreated),
            Subscription::TabClosed {} => self.event_kinds.push(EventKind::TabClosed),
            Subscription::TabFocused {} => self.event_kinds.push(EventKind::TabFocused),
            Subscription::TabRenamed {} => self.event_kinds.push(EventKind::TabRenamed),
            Subscription::PaneCreated {} => self.event_kinds.push(EventKind::PaneCreated),
            Subscription::PaneClosed {} => self.event_kinds.push(EventKind::PaneClosed),
            Subscription::PaneFocused {} => self.event_kinds.push(EventKind::PaneFocused),
            Subscription::PaneExited {} => self.event_kinds.push(EventKind::PaneExited),
            Subscription::PaneOutputMatched {
                pane_id,
                source,
                lines,
                r#match,
                strip_ansi,
            } => {
                let regex = match &r#match {
                    crate::api::schema::OutputMatch::Regex { value } => match Regex::new(value) {
                        Ok(regex) => Some(regex),
                        Err(err) => {
                            return Err(ErrorResponse {
                                id: request_id.to_string(),
                                error: ErrorBody {
                                    code: "invalid_regex".into(),
                                    message: err.to_string(),
                                },
                            });
                        }
                    },
                    crate::api::schema::OutputMatch::Substring { .. } => None,
                };

                let probe = pane_read(
                    format!("{request_id}:sub:{index}:probe"),
                    &pane_id,
                    source,
                    lines,
                    strip_ansi,
                    api_tx,
                );
                probe?;

                self.output_matches.push(ActiveOutputMatchedSubscription {
                    pane_id,
                    source,
                    lines,
                    matcher: r#match,
                    regex,
                    strip_ansi,
                    currently_matching: false,
                    request_prefix: format!("{request_id}:sub:{index}"),
                });
            }
        }
        Ok(())
    }

    /// Returns new messages, with events in the order they happened. All kinds share one
    /// position in the log, because an event can arrive between two separate reads.
    pub(super) fn poll(
        &mut self,
        api_tx: &ApiRequestSender,
        event_hub: &EventHub,
    ) -> Vec<serde_json::Value> {
        let mut messages = Vec::new();
        for (sequence, event) in event_hub.events_after(self.last_sequence) {
            self.last_sequence = sequence;
            if self.event_kinds.contains(&event.event) {
                messages.extend(serde_json::to_value(event));
            }
        }
        for subscription in &mut self.output_matches {
            messages.extend(
                subscription
                    .poll(api_tx)
                    .and_then(|event| serde_json::to_value(event).ok()),
            );
        }
        messages
    }
}

impl ActiveOutputMatchedSubscription {
    fn poll(&mut self, api_tx: &ApiRequestSender) -> Option<SubscriptionEventEnvelope> {
        let read = pane_read(
            format!("{}:read", self.request_prefix),
            &self.pane_id,
            output_match_read_source(&self.source),
            self.lines,
            self.strip_ansi,
            api_tx,
        )
        .ok()?;

        let matched_line = match_output(&read.text, &self.matcher, self.regex.as_ref());
        match matched_line {
            Some(matched_line) => {
                if self.currently_matching {
                    return None;
                }
                self.currently_matching = true;
                Some(SubscriptionEventEnvelope {
                    event: SubscriptionEventKind::PaneOutputMatched,
                    data: SubscriptionEventData::PaneOutputMatched(PaneOutputMatchedEvent {
                        pane_id: self.pane_id.clone(),
                        matched_line,
                        read,
                    }),
                })
            }
            None => {
                self.currently_matching = false;
                None
            }
        }
    }
}

fn pane_read(
    request_id: String,
    pane_id: &str,
    source: crate::api::schema::ReadSource,
    lines: Option<u32>,
    strip_ansi: bool,
    api_tx: &ApiRequestSender,
) -> Result<crate::api::schema::PaneReadResult, ErrorResponse> {
    let response = dispatch_to_app_with_timeout(
        Request {
            id: request_id.clone(),
            method: Method::PaneRead(crate::api::schema::PaneReadParams {
                pane_id: pane_id.to_string(),
                source,
                lines,
                format: crate::api::schema::ReadFormat::Text,
                strip_ansi,
            }),
        },
        api_tx,
        Some(APP_RESPONSE_TIMEOUT),
    );
    let value: serde_json::Value = serde_json::from_str(&response).map_err(|_| ErrorResponse {
        id: request_id.clone(),
        error: ErrorBody {
            code: "internal_error".into(),
            message: "failed to decode pane read response".into(),
        },
    })?;
    if value.get("error").is_some() {
        return serde_json::from_value(value).map_err(|_| ErrorResponse {
            id: request_id,
            error: ErrorBody {
                code: "internal_error".into(),
                message: "failed to decode pane read error".into(),
            },
        });
    }
    serde_json::from_value(value["result"]["read"].clone()).map_err(|_| ErrorResponse {
        id: request_id,
        error: ErrorBody {
            code: "internal_error".into(),
            message: "failed to decode pane read result".into(),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::schema::{EventData, EventEnvelope};

    #[test]
    fn events_of_different_kinds_arrive_in_the_order_they_happened() {
        let (api_tx, _api_rx) = tokio::sync::mpsc::unbounded_channel();
        let event_hub = EventHub::default();
        let mut subscriptions = ActiveSubscriptions::new(
            vec![Subscription::TabFocused {}, Subscription::TabClosed {}],
            "req",
            &api_tx,
        )
        .unwrap();
        for tab_id in ["1", "2"] {
            event_hub.push(EventEnvelope {
                event: EventKind::TabClosed,
                data: EventData::TabClosed {
                    tab_id: tab_id.into(),
                },
            });
            event_hub.push(EventEnvelope {
                event: EventKind::TabFocused,
                data: EventData::TabFocused {
                    tab_id: tab_id.into(),
                },
            });
        }

        let received: Vec<_> = subscriptions
            .poll(&api_tx, &event_hub)
            .into_iter()
            .map(|message| format!("{} {}", message["event"], message["data"]["tab_id"]))
            .collect();

        assert_eq!(
            received,
            [
                r#""tab_closed" "1""#,
                r#""tab_focused" "1""#,
                r#""tab_closed" "2""#,
                r#""tab_focused" "2""#,
            ]
        );
        assert!(subscriptions.poll(&api_tx, &event_hub).is_empty());
    }
}
