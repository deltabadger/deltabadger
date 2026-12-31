//! What the engine tells other modules, without calling into them. Each event is sent after the write it
//! reports has committed. Delivery is in memory and at most once: a crash or stop before a consumer runs loses it. The
//! nightly ledger sync covers a lost OrderRecorded. A lost FundsLow only delays the mail: the funds marker is written with
//! the stamp, and the mail service finds it on its next poll.
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

#[derive(Clone, Debug, PartialEq)]
pub enum EngineEvent {
    /// First own tick, all own rows skipped: 2.x modal notification, after row commits.
    BelowMinimum { bot_id: i64, transaction_ids: Vec<i64> },
    /// A `transactions` row this engine inserted (submitted, failed or skipped) or recovered: what 2.x's Transaction
    /// after_create_commit hears, which enqueues AccountTransaction::SyncJob for the bot's trading key
    ///.
    OrderRecorded { bot_id: i64, transaction_id: i64 },
    /// A tick or a follow-up poll of this bot ran, and may have written its orders (a fill, a cancel, an order found
    /// abandoned): what 2.x's Transaction after_update_commit hears, which broadcasts the row and, through
    /// Bot::UpdateMetricsJob, the bot's figures. Sent after every tick and every poll,
    /// on success and on error, with nothing read to decide: a spurious one costs a coalesced publication, and none can
    /// be lost. Only the figures service hears it.
    OrderUpdated { bot_id: i64 },
    /// The engine stamped `bots.last_end_of_funds_notification` where 2.x sends BotAlertsMailer#end_of_funds and left the
    /// funds mail marker with it: the daily budget per (user, quote asset) was free and is now spent (Bot::Fundable,
    /// Bot::Failable#record_failure!). The mail service's wake.
    FundsLow { bot_id: i64, user_id: i64, quote_asset_id: Option<i64> },
    /// The engine changed the bot's status with an `update!` in 2.x: a tick's claim (`executing`,
    /// Statusable#transition_working!) or a follow-up fill's amount-limit stop (Bot::StopJob → Bot#stop). 2.x's
    /// after_update_commit on the status broadcasts its status and progress bars, its two Start/Stop buttons and the
    /// columns lock.
    StatusChanged { bot_id: i64 },
    /// A condition flipped this basket: redraw its settings and metrics panels.
    Reversed { bot_id: i64 },
    /// PLAN index-as-ingredient slice 5: a basket stored with index groups was composed by a resync: redraw its settings
    /// (its rows, stack chips and composition).
    Recomposed { bot_id: i64 },
    /// A tick of this bot ended, whatever it did: 2.x broadcasts its bars from the job's rescue and from
    /// Bot::BroadcastAfterScheduledActionJob once the next tick is enqueued.
    TickEnded { bot_id: i64 },
    /// A poll (a follow-up or a tick's sweep) or a reversal's cancel wrote this order (Transaction after_update_commit → Bot#broadcast_updated_order).
    OrderWritten { bot_id: i64, transaction_id: i64 },
    /// A signal bot's marker of an order of unknown fate was set or lifted (Bots::Signal#mark_placement_unresolved! and
    /// the recovery that settles its intent): 2.x redraws bots/signals/_unresolved_placement on the bot's page
    /// (Bots::Signal#broadcast_unresolved_placement).
    SignalMarkerChanged { bot_id: i64 },
    /// The bot's unresolved order was settled, or its owner's answer about it did nothing: the page's question
    /// (web::bot::unknown_order) goes, or comes back.
    OrderAnswered { bot_id: i64 },
    /// The status line of a trigger rule has an answer (Bot#broadcast_price_limit_info_update): the engine served the page's
    /// request (`locale`: the request's, as ActiveJob restores the enqueuer's), or a condition write broadcast it from inside
    /// get_price_limit_condition_met? (None: the owner's). The web renders bots/settings/_price_limit_info from the stored info.
    /// `side`: the rule's side (conditions::BUYING / SELLING), D-INFO-SIDE.
    ConditionInfo { bot_id: i64, rule: &'static str, side: &'static str, locale: Option<String> },
    /// A sell of this bot was written closed, or cancelled with a fill, its status or executed figures changed (polling::apply_in):
    /// Transaction's after_commit, which enqueues AccountTransaction::SyncJob for the bot's trading key
    ///, so the ledger arms a wash-sale lock for a sale that filled after it was placed.
    SaleSettled { bot_id: i64 },
    /// An index bot's tick or composition resync was refused, or would be, because the index it follows has no usable
    /// ranking (index::ranking_wanted): the INDICES job's wake (PLAN-A17 A17-4 item 3), once per (external id, provider
    /// fingerprint, the job's slot) in this process (index::ranking_wake).
    RankingMissing { external_id: String },
}

impl EngineEvent {
    pub fn is_warning(&self) -> bool { matches!(self, Self::BelowMinimum { .. }) }
    /// The kinds a subscriber hears unless it asks for others: all but `OrderUpdated`, which only the figures service
    /// wants, and the bot page's own.
    pub fn is_classic(&self) -> bool {
        !matches!(self, Self::OrderUpdated { .. } | Self::BelowMinimum { .. } | Self::StatusChanged { .. } | Self::TickEnded { .. } | Self::OrderWritten { .. }
                        | Self::SignalMarkerChanged { .. } | Self::OrderAnswered { .. } | Self::Reversed { .. } | Self::Recomposed { .. } | Self::ConditionInfo { .. })
    }

    /// What the bot page hears live (web::bot::live): its status, and each order inserted or written.
    pub fn is_live(&self) -> bool {
        matches!(self, Self::StatusChanged { .. } | Self::TickEnded { .. } | Self::OrderWritten { .. } | Self::OrderRecorded { .. } | Self::SignalMarkerChanged { .. } | Self::OrderAnswered { .. } | Self::Reversed { .. } | Self::Recomposed { .. } | Self::ConditionInfo { .. })
    }

    /// An order inserted or written: what the figures service hears.
    pub fn is_order(&self) -> bool {
        matches!(self, EngineEvent::OrderRecorded { .. } | EngineEvent::OrderUpdated { .. })
    }
}

/// The engine's subscribers, each with the kinds it hears. Unbounded: nothing it asked for is dropped while the process
/// lives, and nothing it did not ask for is queued.
#[derive(Default)]
pub struct EngineEvents(Vec<(Interest, UnboundedSender<EngineEvent>)>);

/// The kinds of event a subscriber hears.
pub type Interest = fn(&EngineEvent) -> bool;

impl EngineEvents {
    /// Every event but `OrderUpdated` (`EngineEvent::is_classic`).
    pub fn subscribe(&mut self) -> UnboundedReceiver<EngineEvent> {
        self.subscribe_to(EngineEvent::is_classic)
    }

    /// The events `wants` accepts.
    pub fn subscribe_to(&mut self, wants: Interest) -> UnboundedReceiver<EngineEvent> {
        let (tx, rx) = unbounded_channel();
        self.0.push((wants, tx));
        rx
    }

    pub fn send(&self, e: EngineEvent) {
        for (wants, s) in &self.0 {
            if wants(&e) { let _ = s.send(e.clone()); } // allow-swallow: a dropped subscriber is not the engine's concern
        }
    }
}
