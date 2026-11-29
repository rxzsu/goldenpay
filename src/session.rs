//! [`SessionManager`] — a session wrapper with automatic reconnection.

use crate::client::{GoldenPay, GoldenPaySession};
use crate::config::GoldenPayConfig;
use crate::error::GoldenPayError;
use crate::models::{
    CategoryFilter, CategoryNode, CategorySubcategory, ChatListItem, ChatMessage,
    FetchOrderOptions, MarketOffer, Offer, OfferDetails, OfferEdit, OfferSaveResponse, OrderInfo,
    OrderPage, PriceCalculation, ProfileReview, RaiseOffersResponse, RunnerResponse, UserInfo,
    WithdrawRequest,
};
use crate::offer::OfferEditBuilder;
use std::time::Duration;
use tokio::task::JoinSet;

/// Re-evaluates `$expr` on [`GoldenPayError::Unauthorized`] after reconnecting.
macro_rules! reconnect_on_auth {
    ($self:ident, $expr:expr) => {{
        let result = $expr.await;
        if matches_err_unauthorized(&result) {
            $self.reconnect().await?;
            $expr.await
        } else {
            result
        }
    }};
}

/// Manages an authenticated [`GoldenPaySession`] with automatic reconnection
/// when the session expires (HTTP 401/403).
///
/// All request methods delegate to the inner session; if the request fails
/// with an authentication error, the manager automatically reconnects and
/// retries the request once.
///
/// # Example
///
/// ```ignore
/// use goldenpay::{SessionManager, GoldenPay, GoldenPayConfig};
///
/// let client = GoldenPay::new(config)?;
/// let mut manager = SessionManager::connect(client).await?;
/// let orders = manager.fetch_orders().await?;
/// ```
#[derive(Clone)]
pub struct SessionManager {
    client: GoldenPay,
    session: GoldenPaySession,
}

impl SessionManager {
    /// Creates a manager by connecting to `FunPay` with the given client.
    pub async fn connect(client: GoldenPay) -> Result<Self, GoldenPayError> {
        let session = client.connect().await?;
        Ok(Self { client, session })
    }

    /// Creates a manager from an existing client and session.
    #[must_use]
    pub fn new(client: GoldenPay, session: GoldenPaySession) -> Self {
        Self { client, session }
    }

    /// Explicitly reconnects the session by re-authenticating.
    pub async fn reconnect(&mut self) -> Result<(), GoldenPayError> {
        tracing::warn!("reconnecting session");
        self.session = self.client.connect().await?;
        Ok(())
    }

    /// Returns a reference to the underlying client.
    #[must_use]
    pub fn client(&self) -> &GoldenPay {
        &self.client
    }

    /// Returns a reference to the underlying session.
    #[must_use]
    pub fn session(&self) -> &GoldenPaySession {
        &self.session
    }

    /// Returns a mutable reference to the underlying session.
    pub fn session_mut(&mut self) -> &mut GoldenPaySession {
        &mut self.session
    }

    /// Checks whether the current session is still valid.
    ///
    /// Performs a lightweight HTTP request to the home page.
    /// Returns `false` if the server is unreachable or returns an error.
    pub async fn check_connection(&self) -> bool {
        self.session.check_connection().await
    }

    /// Fetches the current account balance from the top navigation bar.
    pub async fn fetch_balance(&mut self) -> Result<f64, GoldenPayError> {
        reconnect_on_auth!(self, self.session.fetch_balance())
    }

    /// Checks if the configured proxy works correctly by requesting the home page.
    pub async fn validate_proxy(&self) -> Result<bool, GoldenPayError> {
        self.client.validate_proxy().await
    }

    /// Rotates the golden key and reconnects with the new credentials.
    ///
    /// On success the session is re-established with the new key.
    /// On failure the old session is preserved.
    pub async fn rotate_key(&mut self, new_key: impl Into<String>) -> Result<(), GoldenPayError> {
        self.client.set_golden_key(new_key);
        self.reconnect().await
    }

    /// Returns authenticated user metadata.
    #[must_use]
    pub fn user(&self) -> &UserInfo {
        self.session.user()
    }

    /// Returns the polling interval between event checks.
    #[must_use]
    pub fn poll_interval(&self) -> Duration {
        self.session.poll_interval()
    }

    /// Returns the runtime configuration.
    #[must_use]
    pub fn config(&self) -> &GoldenPayConfig {
        self.session.config()
    }

    /// Returns live client request metrics.
    #[must_use]
    pub fn metrics(&self) -> &crate::client::Metrics {
        self.session.metrics()
    }

    /// Sends a chat message to a dialog, with auto-reconnect on auth error.
    pub async fn send_message(
        &mut self,
        chat_id: &str,
        text: &str,
    ) -> Result<RunnerResponse, GoldenPayError> {
        reconnect_on_auth!(self, self.session.send_message(chat_id, text))
    }

    /// Sends chat messages to multiple dialogs concurrently.
    ///
    /// Returns individual results; if an auth error is detected, the session
    /// is reconnected before returning.
    pub async fn send_messages(
        &mut self,
        messages: impl IntoIterator<Item = (String, String)>,
    ) -> Result<Vec<Result<RunnerResponse, GoldenPayError>>, GoldenPayError> {
        let mut set = JoinSet::new();
        let session = self.session.clone();
        for (chat_id, text) in messages {
            let session = session.clone();
            set.spawn(async move { session.send_message(&chat_id, &text).await });
        }

        let mut results = Vec::with_capacity(set.len());
        let mut needs_reconnect = false;
        while let Some(joined) = set.join_next().await {
            let result = joined
                .unwrap_or_else(|e| Err(GoldenPayError::parse("send_messages", e.to_string())));
            if matches_err_unauthorized(&result) {
                needs_reconnect = true;
            }
            results.push(result);
        }
        if needs_reconnect {
            self.reconnect().await?;
        }
        Ok(results)
    }

    /// Fetches multiple order pages concurrently.
    ///
    /// Returns individual results; if an auth error is detected, the session
    /// is reconnected before returning.
    pub async fn fetch_orders_batch(
        &mut self,
        order_ids: impl IntoIterator<Item = impl Into<String>>,
    ) -> Result<Vec<Result<OrderPage, GoldenPayError>>, GoldenPayError> {
        let mut set = JoinSet::new();
        let session = self.session.clone();
        for order_id in order_ids {
            let oid: String = order_id.into();
            let session = session.clone();
            set.spawn(async move { session.fetch_order_page(&oid).await });
        }

        let mut results = Vec::with_capacity(set.len());
        let mut needs_reconnect = false;
        while let Some(joined) = set.join_next().await {
            let result = joined.unwrap_or_else(|e| {
                Err(GoldenPayError::parse("fetch_orders_batch", e.to_string()))
            });
            if matches_err_unauthorized(&result) {
                needs_reconnect = true;
            }
            results.push(result);
        }
        if needs_reconnect {
            self.reconnect().await?;
        }
        Ok(results)
    }

    /// Fetches current order shortcuts from the trade page.
    pub async fn fetch_orders(&mut self) -> Result<Vec<OrderInfo>, GoldenPayError> {
        reconnect_on_auth!(self, self.session.fetch_orders())
    }

    /// Fetches orders filtered by the given options.
    pub async fn fetch_orders_with(
        &mut self,
        options: &FetchOrderOptions,
    ) -> Result<Vec<OrderInfo>, GoldenPayError> {
        self.fetch_orders()
            .await
            .map(|orders| options.filter(orders))
    }

    /// Calculates statistics for orders matching the provided options.
    pub async fn calculate_statistics(
        &mut self,
        options: &FetchOrderOptions,
    ) -> Result<crate::models::StoreStatistics, GoldenPayError> {
        reconnect_on_auth!(self, self.session.calculate_statistics(options))
    }

    /// Fetches only paid orders from the trade page.
    pub async fn fetch_paid_orders(&mut self) -> Result<Vec<OrderInfo>, GoldenPayError> {
        reconnect_on_auth!(self, self.session.fetch_paid_orders())
    }

    /// Loads a single order page with parsed metadata and secrets.
    pub async fn fetch_order_page(&mut self, order_id: &str) -> Result<OrderPage, GoldenPayError> {
        reconnect_on_auth!(self, self.session.fetch_order_page(order_id))
    }

    /// Fetches messages from a chat through the runner endpoint.
    pub async fn fetch_chat_messages(
        &mut self,
        chat_id: &str,
    ) -> Result<Vec<ChatMessage>, GoldenPayError> {
        reconnect_on_auth!(self, self.session.fetch_chat_messages(chat_id))
    }

    /// Fetches your offers for a given node.
    pub async fn fetch_my_offers(&mut self, node_id: i64) -> Result<Vec<Offer>, GoldenPayError> {
        reconnect_on_auth!(self, self.session.fetch_my_offers(node_id))
    }

    /// Fetches public market offers for a given node.
    pub async fn fetch_market_offers(
        &mut self,
        node_id: i64,
    ) -> Result<Vec<MarketOffer>, GoldenPayError> {
        reconnect_on_auth!(self, self.session.fetch_market_offers(node_id))
    }

    /// Loads editable offer details and dynamic custom fields.
    pub async fn fetch_offer_details(
        &mut self,
        node_id: i64,
        offer_id: i64,
    ) -> Result<OfferDetails, GoldenPayError> {
        reconnect_on_auth!(self, self.session.fetch_offer_details(node_id, offer_id))
    }

    /// Applies an offer edit patch on top of current remote values.
    pub async fn edit_offer(
        &mut self,
        node_id: i64,
        offer_id: i64,
        patch: OfferEdit,
    ) -> Result<OfferSaveResponse, GoldenPayError> {
        reconnect_on_auth!(
            self,
            self.session.edit_offer(node_id, offer_id, patch.clone())
        )
    }

    /// Applies an offer edit built through [`OfferEditBuilder`].
    pub async fn edit_offer_with(
        &mut self,
        node_id: i64,
        offer_id: i64,
        builder: OfferEditBuilder,
    ) -> Result<OfferSaveResponse, GoldenPayError> {
        self.edit_offer(node_id, offer_id, builder.build()).await
    }

    /// Creates a new offer with the provided details.
    pub async fn create_offer(
        &mut self,
        node_id: i64,
        details: OfferEdit,
    ) -> Result<OfferSaveResponse, GoldenPayError> {
        reconnect_on_auth!(self, self.session.create_offer(node_id, details.clone()))
    }

    /// Creates a new offer using an [`OfferEditBuilder`].
    pub async fn create_offer_with(
        &mut self,
        node_id: i64,
        builder: OfferEditBuilder,
    ) -> Result<OfferSaveResponse, GoldenPayError> {
        self.create_offer(node_id, builder.build()).await
    }

    /// Calculates price information for a node.
    pub async fn calc_price(
        &mut self,
        node_id: i64,
        price: f64,
    ) -> Result<PriceCalculation, GoldenPayError> {
        reconnect_on_auth!(self, self.session.calc_price(node_id, price))
    }

    /// Lists subcategories for a given node.
    pub async fn fetch_category_subcategories(
        &mut self,
        node_id: i64,
    ) -> Result<Vec<CategorySubcategory>, GoldenPayError> {
        reconnect_on_auth!(self, self.session.fetch_category_subcategories(node_id))
    }

    /// Lists available category filters for a given node.
    pub async fn fetch_category_filters(
        &mut self,
        node_id: i64,
    ) -> Result<Vec<CategoryFilter>, GoldenPayError> {
        reconnect_on_auth!(self, self.session.fetch_category_filters(node_id))
    }

    /// Fetches category filters and subcategories using a single page load.
    pub async fn fetch_category_metadata(
        &mut self,
        node_id: i64,
    ) -> Result<(Vec<CategorySubcategory>, Vec<CategoryFilter>), GoldenPayError> {
        reconnect_on_auth!(self, self.session.fetch_category_metadata(node_id))
    }

    /// Fetches the full category tree from the marketplace root.
    pub async fn fetch_category_tree(&mut self) -> Result<Vec<CategoryNode>, GoldenPayError> {
        reconnect_on_auth!(self, self.session.fetch_category_tree())
    }

    /// Raises all offers in the specified game/category.
    pub async fn raise_offers(
        &mut self,
        node_id: i64,
    ) -> Result<RaiseOffersResponse, GoldenPayError> {
        reconnect_on_auth!(self, self.session.raise_offers(node_id))
    }

    /// Refunds a paid order by ID.
    pub async fn refund_order(&mut self, order_id: &str) -> Result<RunnerResponse, GoldenPayError> {
        reconnect_on_auth!(self, self.session.refund_order(order_id))
    }

    /// Leaves a review for an order (rating 1..=5).
    pub async fn leave_review(
        &mut self,
        order_id: &str,
        rating: i32,
        text: &str,
    ) -> Result<RunnerResponse, GoldenPayError> {
        reconnect_on_auth!(self, self.session.leave_review(order_id, rating, text))
    }

    /// Sends a reply to a buyer's review for a given order.
    pub async fn reply_to_review(
        &mut self,
        order_id: &str,
        text: &str,
    ) -> Result<RunnerResponse, GoldenPayError> {
        reconnect_on_auth!(self, self.session.reply_to_review(order_id, text))
    }

    /// Fetches all received reviews from the specified user's profile.
    pub async fn fetch_profile_reviews(
        &mut self,
        user_id: i64,
    ) -> Result<Vec<ProfileReview>, GoldenPayError> {
        reconnect_on_auth!(self, self.session.fetch_profile_reviews(user_id))
    }

    /// Sends a heartbeat/ping to the runner endpoint to maintain online status.
    pub async fn ping(&mut self) -> Result<RunnerResponse, GoldenPayError> {
        reconnect_on_auth!(self, self.session.ping())
    }

    /// Uploads a file/image to a chat, returning the parsed JSON details.
    pub async fn upload_chat_file(
        &mut self,
        chat_id: &str,
        file_bytes: &[u8],
        filename: &str,
    ) -> Result<serde_json::Value, GoldenPayError> {
        reconnect_on_auth!(
            self,
            self.session.upload_chat_file(chat_id, file_bytes, filename)
        )
    }

    /// Initiates a balance withdrawal request.
    pub async fn withdraw(
        &mut self,
        request: &WithdrawRequest,
    ) -> Result<RunnerResponse, GoldenPayError> {
        reconnect_on_auth!(self, self.session.withdraw(request))
    }

    /// Automatically sets the offer price to undercut the lowest competitor's price.
    pub async fn undercut_price(
        &mut self,
        node_id: i64,
        offer_id: i64,
        undercut_by: f64,
        min_price: f64,
    ) -> Result<OfferSaveResponse, GoldenPayError> {
        reconnect_on_auth!(
            self,
            self.session
                .undercut_price(node_id, offer_id, undercut_by, min_price)
        )
    }

    /// Deactivates all active offers for the specified node.
    pub async fn deactivate_all_offers(&mut self, node_id: i64) -> Result<(), GoldenPayError> {
        let offers = self.fetch_my_offers(node_id).await?;
        let active_offers: Vec<_> = offers.into_iter().filter(|o| o.active).collect();

        for offer in active_offers {
            self.edit_offer_with(node_id, offer.id, OfferEditBuilder::new().active(false))
                .await?;
        }

        Ok(())
    }

    /// Deletes all offers for the specified node.
    pub async fn delete_all_offers(&mut self, node_id: i64) -> Result<(), GoldenPayError> {
        let offers = self.fetch_my_offers(node_id).await?;

        for offer in offers {
            self.edit_offer_with(node_id, offer.id, OfferEditBuilder::new().deleted(true))
                .await?;
        }

        Ok(())
    }

    /// Deletes a single offer by ID.
    pub async fn delete_offer(
        &mut self,
        node_id: i64,
        offer_id: i64,
    ) -> Result<(), GoldenPayError> {
        reconnect_on_auth!(self, self.session.delete_offer(node_id, offer_id))
    }

    /// Fetches all chat conversations from the `/chat/` page.
    pub async fn fetch_chat_list(&mut self) -> Result<Vec<ChatListItem>, GoldenPayError> {
        reconnect_on_auth!(self, self.session.fetch_chat_list())
    }

    /// Fetches completed sales from `/orders/sell`.
    pub async fn fetch_sold_orders(&mut self) -> Result<Vec<OrderInfo>, GoldenPayError> {
        reconnect_on_auth!(self, self.session.fetch_sold_orders())
    }

    /// Applies the same patch to every offer in a category.
    pub async fn edit_all_offers(
        &mut self,
        node_id: i64,
        patch: OfferEdit,
    ) -> Result<(), GoldenPayError> {
        reconnect_on_auth!(self, self.session.edit_all_offers(node_id, patch.clone()))
    }

    /// Multiplies the price of every offer in a category by `factor`.
    pub async fn scale_prices(&mut self, node_id: i64, factor: f64) -> Result<(), GoldenPayError> {
        reconnect_on_auth!(self, self.session.scale_prices(node_id, factor))
    }
}

fn matches_err_unauthorized<T>(result: &Result<T, GoldenPayError>) -> bool {
    matches!(result, Err(GoldenPayError::Unauthorized))
}
