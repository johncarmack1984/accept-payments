use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use aws_sdk_dynamodb::types::{AttributeValue, ReturnValue};
use axum::{
    extract::{Path, Query, State},
    http::{
        header::{COOKIE, HOST, LOCATION, SET_COOKIE},
        HeaderMap, HeaderValue,
    },
    response::{IntoResponse, Json, Response},
    routing::{get, post},
    Router,
};
use jsonwebtoken::{decode, encode, DecodingKey, EncodingKey, Header, Validation};
use lambda_http::{http::StatusCode, run, tracing, Error};
use serde::{Deserialize, Serialize};
use stripe::Client as StripeClient;
use stripe_checkout::checkout_session::{
    CreateCheckoutSession, CreateCheckoutSessionLineItems, CreateCheckoutSessionLineItemsPriceData,
    CreateCheckoutSessionPaymentMethodTypes, ProductData, RetrieveCheckoutSession,
};
use stripe_checkout::CheckoutSessionMode;
use stripe_shared::{CheckoutSession, CheckoutSessionPaymentStatus};
use stripe_types::Currency;
use stripe_webhook::{EventObject, EventType, Webhook};
use uuid::Uuid;

// Item id 0 is the atomic counter that hands out sequential post ids. It
// never carries post fields, so item_to_post naturally excludes it from reads.
const COUNTER_ID: i64 = 0;

#[derive(Serialize)]
struct Post {
    id: i64,
    title: String,
    content: String,
    published: bool,
}

#[derive(Deserialize)]
struct NewPost {
    title: String,
    content: String,
    published: bool,
}

#[derive(Deserialize)]
struct NewCheckout {
    amount_cents: i64,
    description: String,
}

#[derive(Serialize)]
struct CheckoutCreated {
    session_id: String,
    url: String,
}

#[derive(Serialize)]
struct Payment {
    event_id: String,
    session_id: String,
    amount_total: i64,
    currency: String,
    created: i64,
}

// Invoicing — independent of Stripe. We issue an invoice and the client pays it
// directly (ACH/wire to the remit-to instructions); status is set by hand for now.
#[derive(Clone, Serialize, Deserialize)]
struct LineItem {
    description: String,
    quantity: i64,
    unit_amount_cents: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum InvoiceStatus {
    Open,
    Paid,
    Void,
}

#[derive(Clone, Serialize, Deserialize)]
struct Invoice {
    // opaque, unguessable id; also the token in the public /i/<id> link
    id: String,
    number: i64,
    status: InvoiceStatus,
    client_name: String,
    client_email: Option<String>,
    po_number: Option<String>,
    line_items: Vec<LineItem>,
    currency: String,
    notes: Option<String>,
    issued_at: i64,
    due_at: i64,
    created: i64,
    paid_at: Option<i64>,
}

#[derive(Deserialize)]
struct NewInvoice {
    client_name: String,
    #[serde(default)]
    client_email: Option<String>,
    #[serde(default)]
    po_number: Option<String>,
    line_items: Vec<LineItem>,
    #[serde(default)]
    currency: Option<String>,
    #[serde(default)]
    notes: Option<String>,
    #[serde(default)]
    due_in_days: Option<u32>,
}

#[derive(Deserialize)]
struct UpdateInvoice {
    status: InvoiceStatus,
}

// The client-facing view from GET /invoice/<token>: the invoice plus its
// authoritative total and our pay-to details (from env, shown on every invoice).
#[derive(Serialize)]
struct PublicInvoice {
    number: i64,
    status: InvoiceStatus,
    client_name: String,
    po_number: Option<String>,
    line_items: Vec<LineItem>,
    currency: String,
    total: i64,
    issued_at: i64,
    due_at: i64,
    paid_at: Option<i64>,
    business_name: Option<String>,
    remit_to: Option<String>,
}

// Merchant profile shown on every invoice — editable via the admin UI, not a
// deploy-time env var, so the business name and pay-to details can change
// without a redeploy. Stored as a singleton item (id "settings") in the
// invoices table.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Settings {
    business_name: Option<String>,
    remit_to: Option<String>,
}

type ServerError = (StatusCode, String);

// The request host, read ONLY from the `Host` header. The axum 0.7 extractor
// (deprecated upstream in 0.8, axum#3442) preferred `X-Forwarded-Host`, which
// nothing trusted sets in front of the Function URL — any caller could spoof
// the origin baked into Stripe receipt URLs and OAuth redirects. The Function
// URL always supplies the real `Host`.
fn request_host(headers: &HeaderMap) -> Result<String, ServerError> {
    headers
        .get(HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
        .ok_or((StatusCode::BAD_REQUEST, "missing Host header".to_string()))
}

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|value| !value.is_empty())
}

#[derive(Clone)]
struct Db {
    client: aws_sdk_dynamodb::Client,
    table: String,
    payments_table: String,
    // None until the Stripe secrets are configured; payment routes 503 cleanly
    stripe: Option<StripeClient>,
    webhook_secret: Option<String>,
    // origin of the SPA (e.g. http://localhost:47305); checkout redirect URLs
    // point here, falling back to the request host when unset
    web_origin: Option<String>,
    invoices_table: String,
}

impl Db {
    async fn new() -> Self {
        let config = aws_config::load_defaults(aws_config::BehaviorVersion::latest()).await;
        Self {
            client: aws_sdk_dynamodb::Client::new(&config),
            table: env_nonempty("DB_TABLE").unwrap_or_else(|| "accept-payments-posts".to_string()),
            payments_table: env_nonempty("PAYMENTS_TABLE")
                .unwrap_or_else(|| "accept-payments-payments".to_string()),
            stripe: env_nonempty("STRIPE_SECRET_KEY").map(StripeClient::new),
            webhook_secret: env_nonempty("STRIPE_WEBHOOK_SECRET"),
            web_origin: env_nonempty("WEB_ORIGIN"),
            invoices_table: env_nonempty("INVOICES_TABLE")
                .unwrap_or_else(|| "accept-payments-invoices".to_string()),
        }
    }

    async fn next_id(&self) -> Result<i64, ServerError> {
        let counter = self
            .client
            .update_item()
            .table_name(&self.table)
            .key("id", AttributeValue::N(COUNTER_ID.to_string()))
            .update_expression("ADD next_id :one")
            .expression_attribute_values(":one", AttributeValue::N("1".to_string()))
            .return_values(ReturnValue::UpdatedNew)
            .send()
            .await
            .map_err(internal_server_error)?;

        counter
            .attributes()
            .and_then(|attrs| attrs.get("next_id"))
            .and_then(|value| value.as_n().ok())
            .and_then(|n| n.parse().ok())
            .ok_or((
                StatusCode::INTERNAL_SERVER_ERROR,
                "counter returned no value".to_string(),
            ))
    }

    async fn record_payment(
        &self,
        event_id: &str,
        session: &CheckoutSession,
    ) -> Result<(), ServerError> {
        let currency = session
            .currency
            .as_ref()
            .map(|currency| currency.to_string())
            .unwrap_or_else(|| "usd".to_string());

        let result = self
            .client
            .put_item()
            .table_name(&self.payments_table)
            .item("event_id", AttributeValue::S(event_id.to_string()))
            .item("session_id", AttributeValue::S(session.id.to_string()))
            .item(
                "amount_total",
                AttributeValue::N(session.amount_total.unwrap_or(0).to_string()),
            )
            .item("currency", AttributeValue::S(currency))
            .item("created", AttributeValue::N(session.created.to_string()))
            // webhook deliveries retry; the event id makes replays a no-op
            .condition_expression("attribute_not_exists(event_id)")
            .send()
            .await;

        match result {
            Ok(_) => Ok(()),
            Err(err)
                if err
                    .as_service_error()
                    .is_some_and(|err| err.is_conditional_check_failed_exception()) =>
            {
                Ok(())
            }
            Err(err) => Err(internal_server_error(err)),
        }
    }

    async fn next_invoice_number(&self) -> Result<i64, ServerError> {
        let counter = self
            .client
            .update_item()
            .table_name(&self.invoices_table)
            .key("id", AttributeValue::S("counter".to_string()))
            .update_expression("ADD next_number :one")
            .expression_attribute_values(":one", AttributeValue::N("1".to_string()))
            .return_values(ReturnValue::UpdatedNew)
            .send()
            .await
            .map_err(internal_server_error)?;

        counter
            .attributes()
            .and_then(|attrs| attrs.get("next_number"))
            .and_then(|value| value.as_n().ok())
            .and_then(|n| n.parse().ok())
            .ok_or((
                StatusCode::INTERNAL_SERVER_ERROR,
                "counter returned no value".to_string(),
            ))
    }

    // Invoices are stored as a JSON blob under their id; only the id (and the
    // counter item's next_number) are top-level attributes.
    async fn put_invoice(&self, invoice: &Invoice) -> Result<(), ServerError> {
        let data = serde_json::to_string(invoice).map_err(internal_server_error)?;
        self.client
            .put_item()
            .table_name(&self.invoices_table)
            .item("id", AttributeValue::S(invoice.id.clone()))
            .item("data", AttributeValue::S(data))
            .send()
            .await
            .map_err(internal_server_error)?;
        Ok(())
    }

    async fn fetch_invoice(&self, id: &str) -> Result<Option<Invoice>, ServerError> {
        let item = self
            .client
            .get_item()
            .table_name(&self.invoices_table)
            .key("id", AttributeValue::S(id.to_string()))
            .send()
            .await
            .map_err(internal_server_error)?;
        Ok(item.item().and_then(item_to_invoice))
    }

    async fn fetch_invoices(&self) -> Result<Vec<Invoice>, ServerError> {
        let mut invoices = Vec::new();
        let mut start_key = None;

        loop {
            let page = self
                .client
                .scan()
                .table_name(&self.invoices_table)
                .set_exclusive_start_key(start_key)
                .send()
                .await
                .map_err(internal_server_error)?;

            invoices.extend(page.items().iter().filter_map(item_to_invoice));

            start_key = page.last_evaluated_key().cloned();
            if start_key.is_none() {
                break;
            }
        }

        invoices.sort_by_key(|invoice| std::cmp::Reverse(invoice.number));
        Ok(invoices)
    }

    async fn fetch_settings(&self) -> Result<Settings, ServerError> {
        let item = self
            .client
            .get_item()
            .table_name(&self.invoices_table)
            .key("id", AttributeValue::S("settings".to_string()))
            .send()
            .await
            .map_err(internal_server_error)?;
        // absent or unparseable settings fall back to empty defaults
        let settings = item
            .item()
            .and_then(|item| item.get("data"))
            .and_then(|value| value.as_s().ok())
            .and_then(|data| serde_json::from_str(data).ok())
            .unwrap_or_default();
        Ok(settings)
    }

    async fn put_settings(&self, settings: &Settings) -> Result<(), ServerError> {
        let data = serde_json::to_string(settings).map_err(internal_server_error)?;
        self.client
            .put_item()
            .table_name(&self.invoices_table)
            .item("id", AttributeValue::S("settings".to_string()))
            .item("data", AttributeValue::S(data))
            .send()
            .await
            .map_err(internal_server_error)?;
        Ok(())
    }
}

fn item_to_post(item: &HashMap<String, AttributeValue>) -> Option<Post> {
    Some(Post {
        id: item.get("id")?.as_n().ok()?.parse().ok()?,
        title: item.get("title")?.as_s().ok()?.clone(),
        content: item.get("content")?.as_s().ok()?.clone(),
        published: *item.get("published")?.as_bool().ok()?,
    })
}

async fn create_post(
    State(db): State<Db>,
    Json(post): Json<NewPost>,
) -> Result<Json<Post>, ServerError> {
    let post = Post {
        id: db.next_id().await?,
        title: post.title,
        content: post.content,
        published: post.published,
    };

    db.client
        .put_item()
        .table_name(&db.table)
        .item("id", AttributeValue::N(post.id.to_string()))
        .item("title", AttributeValue::S(post.title.clone()))
        .item("content", AttributeValue::S(post.content.clone()))
        .item("published", AttributeValue::Bool(post.published))
        .send()
        .await
        .map_err(internal_server_error)?;

    Ok(Json(post))
}

async fn list_posts(State(db): State<Db>) -> Result<Json<Vec<Post>>, ServerError> {
    let mut posts = Vec::new();
    let mut start_key = None;

    loop {
        let page = db
            .client
            .scan()
            .table_name(&db.table)
            // "published" must go through a name alias in case it ever lands
            // on DynamoDB's reserved word list
            .filter_expression("#p = :true")
            .expression_attribute_names("#p", "published")
            .expression_attribute_values(":true", AttributeValue::Bool(true))
            .set_exclusive_start_key(start_key)
            .send()
            .await
            .map_err(internal_server_error)?;

        posts.extend(page.items().iter().filter_map(item_to_post));

        start_key = page.last_evaluated_key().cloned();
        if start_key.is_none() {
            break;
        }
    }

    // Scan returns items in hash order; keep the old insertion-order behavior
    posts.sort_by_key(|post| post.id);
    Ok(Json(posts))
}

async fn get_post(
    State(db): State<Db>,
    Path(post_id): Path<i64>,
) -> Result<Json<Post>, ServerError> {
    let item = db
        .client
        .get_item()
        .table_name(&db.table)
        .key("id", AttributeValue::N(post_id.to_string()))
        .send()
        .await
        .map_err(internal_server_error)?;

    item.item()
        .and_then(item_to_post)
        .map(Json)
        .ok_or((StatusCode::NOT_FOUND, format!("no post with id {post_id}")))
}

async fn delete_post(State(db): State<Db>, Path(post_id): Path<i64>) -> Result<(), ServerError> {
    // deleting the counter would restart id assignment and collide with
    // existing posts
    if post_id == COUNTER_ID {
        return Err((StatusCode::NOT_FOUND, format!("no post with id {post_id}")));
    }

    db.client
        .delete_item()
        .table_name(&db.table)
        .key("id", AttributeValue::N(post_id.to_string()))
        .send()
        .await
        .map_err(internal_server_error)?;

    Ok(())
}

fn item_to_payment(item: &HashMap<String, AttributeValue>) -> Option<Payment> {
    Some(Payment {
        event_id: item.get("event_id")?.as_s().ok()?.clone(),
        session_id: item.get("session_id")?.as_s().ok()?.clone(),
        amount_total: item.get("amount_total")?.as_n().ok()?.parse().ok()?,
        currency: item.get("currency")?.as_s().ok()?.clone(),
        created: item.get("created")?.as_n().ok()?.parse().ok()?,
    })
}

async fn create_checkout(
    State(db): State<Db>,
    headers: HeaderMap,
    Json(checkout): Json<NewCheckout>,
) -> Result<Json<CheckoutCreated>, ServerError> {
    let host = request_host(&headers)?;
    let stripe = db.stripe.as_ref().ok_or((
        StatusCode::SERVICE_UNAVAILABLE,
        "payments are not configured".to_string(),
    ))?;

    // Stripe's minimum charge is $0.50; cap keeps test-mode fat fingers sane
    if !(50..=1_000_000).contains(&checkout.amount_cents) {
        return Err((
            StatusCode::BAD_REQUEST,
            "amount_cents must be between 50 and 1000000".to_string(),
        ));
    }

    // the SPA renders the receipt; fall back to the request host if unconfigured
    let web_origin = db
        .web_origin
        .clone()
        .unwrap_or_else(|| format!("https://{host}"));
    let success_url = format!("{web_origin}/success?session_id={{CHECKOUT_SESSION_ID}}");
    let cancel_url = format!("{web_origin}/cancel");

    // ACH debit runs 0.8% capped at $5 vs 2.9% + 30¢ for cards; offer both
    // and let the customer pick
    let line_item = CreateCheckoutSessionLineItems {
        quantity: Some(1),
        price_data: Some(CreateCheckoutSessionLineItemsPriceData {
            unit_amount: Some(checkout.amount_cents),
            product_data: Some(ProductData::new(checkout.description.clone())),
            ..CreateCheckoutSessionLineItemsPriceData::new(Currency::USD)
        }),
        ..Default::default()
    };

    let session = CreateCheckoutSession::new()
        .mode(CheckoutSessionMode::Payment)
        .payment_method_types(vec![
            CreateCheckoutSessionPaymentMethodTypes::Card,
            CreateCheckoutSessionPaymentMethodTypes::UsBankAccount,
        ])
        .success_url(success_url)
        .cancel_url(cancel_url)
        .line_items(vec![line_item])
        .send(stripe)
        .await
        .map_err(internal_server_error)?;
    let url = session.url.clone().ok_or((
        StatusCode::INTERNAL_SERVER_ERROR,
        "checkout session has no url".to_string(),
    ))?;

    Ok(Json(CheckoutCreated {
        session_id: session.id.to_string(),
        url,
    }))
}

#[derive(Serialize)]
struct SessionStatus {
    id: String,
    payment_status: &'static str,
    amount_total: Option<i64>,
    currency: Option<String>,
}

// The SPA's /success route reads ?session_id and fetches this to render the
// receipt — telling a settled card payment ("paid") apart from an ACH debit
// that is still clearing ("unpaid").
async fn get_session(
    State(db): State<Db>,
    Path(id): Path<String>,
) -> Result<Json<SessionStatus>, ServerError> {
    let stripe = db.stripe.as_ref().ok_or((
        StatusCode::SERVICE_UNAVAILABLE,
        "payments are not configured".to_string(),
    ))?;

    let session = RetrieveCheckoutSession::new(id.as_str())
        .send(stripe)
        .await
        .map_err(internal_server_error)?;

    Ok(Json(SessionStatus {
        id: session.id.to_string(),
        payment_status: payment_status_str(&session.payment_status),
        amount_total: session.amount_total,
        currency: session
            .currency
            .as_ref()
            .map(|currency| currency.to_string()),
    }))
}

// Cards settle inside the session (paid); ACH debits land unpaid and settle
// days later. The frontend keys its receipt messaging on this.
fn payment_status_str(status: &CheckoutSessionPaymentStatus) -> &'static str {
    match status {
        CheckoutSessionPaymentStatus::Paid => "paid",
        CheckoutSessionPaymentStatus::Unpaid => "unpaid",
        _ => "no_payment_required",
    }
}

async fn stripe_webhook(
    State(db): State<Db>,
    headers: HeaderMap,
    body: String,
) -> Result<StatusCode, ServerError> {
    let secret = db.webhook_secret.as_ref().ok_or((
        StatusCode::SERVICE_UNAVAILABLE,
        "payments are not configured".to_string(),
    ))?;

    let signature = headers
        .get("stripe-signature")
        .and_then(|value| value.to_str().ok())
        .ok_or((
            StatusCode::BAD_REQUEST,
            "missing stripe-signature header".to_string(),
        ))?;

    let event = Webhook::construct_event(&body, signature, secret)
        .map_err(|err| (StatusCode::BAD_REQUEST, err.to_string()))?;

    // 1.0 gives each checkout.session.* event its own EventObject variant (each
    // still carrying the session); pull the session out of the ones we act on.
    // Unhandled event types are acknowledged so Stripe stops retrying them.
    let session = match event.data.object {
        EventObject::CheckoutSessionCompleted(session)
        | EventObject::CheckoutSessionAsyncPaymentSucceeded(session)
        | EventObject::CheckoutSessionAsyncPaymentFailed(session) => session,
        _ => return Ok(StatusCode::OK),
    };

    if recordable(&event.type_, &session.payment_status) {
        db.record_payment(event.id.as_str(), &session).await?;
    } else if event.type_ == EventType::CheckoutSessionAsyncPaymentFailed {
        // the debit bounced; nothing was recorded, but leave a trail
        tracing::warn!(session = %session.id, "async payment failed");
    }

    Ok(StatusCode::OK)
}

// Cards settle inside the session, so completed arrives already Paid. ACH
// debits complete the session Unpaid and settle days later via
// async_payment_succeeded — payment_status, not the event type, decides
// whether money actually moved.
fn recordable(event_type: &EventType, payment_status: &CheckoutSessionPaymentStatus) -> bool {
    matches!(
        event_type,
        EventType::CheckoutSessionCompleted | EventType::CheckoutSessionAsyncPaymentSucceeded
    ) && *payment_status == CheckoutSessionPaymentStatus::Paid
}

async fn list_payments(
    headers: HeaderMap,
    State(db): State<Db>,
) -> Result<Json<Vec<Payment>>, ServerError> {
    check_admin(&headers)?;

    let mut payments = Vec::new();
    let mut start_key = None;

    loop {
        let page = db
            .client
            .scan()
            .table_name(&db.payments_table)
            .set_exclusive_start_key(start_key)
            .send()
            .await
            .map_err(internal_server_error)?;

        payments.extend(page.items().iter().filter_map(item_to_payment));

        start_key = page.last_evaluated_key().cloned();
        if start_key.is_none() {
            break;
        }
    }

    payments.sort_by_key(|payment| std::cmp::Reverse(payment.created));
    Ok(Json(payments))
}

fn item_to_invoice(item: &HashMap<String, AttributeValue>) -> Option<Invoice> {
    // the number-counter item carries no "data" attribute, so it's skipped here
    let data = item.get("data")?.as_s().ok()?;
    serde_json::from_str(data).ok()
}

fn invoice_total(line_items: &[LineItem]) -> i64 {
    line_items
        .iter()
        .map(|item| item.quantity.saturating_mul(item.unit_amount_cents))
        .sum()
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0)
}

// A signed (HS256) session cookie set after GitHub OAuth; `sub` is the login.
#[derive(Serialize, Deserialize)]
struct Session {
    sub: String,
    exp: usize,
}

const SESSION_COOKIE: &str = "session";
const STATE_COOKIE: &str = "oauth_state";
const SESSION_TTL_SECS: i64 = 7 * 24 * 60 * 60;

fn issue_session(login: &str, secret: &str) -> Option<String> {
    let claims = Session {
        sub: login.to_string(),
        exp: (now_secs() + SESSION_TTL_SECS) as usize,
    };
    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(secret.as_bytes()).ok()?,
    )
    .ok()
}

fn verify_session(token: &str, secret: &str) -> Option<String> {
    decode::<Session>(
        token,
        &DecodingKey::from_secret(secret.as_bytes()).ok()?,
        &Validation::default(),
    )
    .ok()
    .map(|data| data.claims.sub)
}

// pull a single cookie value out of the Cookie header
fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value)
}

fn cookie_header(name: &str, value: &str, max_age: i64) -> Option<HeaderValue> {
    HeaderValue::from_str(&format!(
        "{name}={value}; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age={max_age}"
    ))
    .ok()
}

// Admin routes require a session cookie whose login matches ADMIN_GITHUB_LOGIN.
// Without OAuth configured the admin side is closed, not open.
fn check_admin(headers: &HeaderMap) -> Result<(), ServerError> {
    let (Some(secret), Some(allowed)) = (
        env_nonempty("SESSION_SECRET"),
        env_nonempty("ADMIN_GITHUB_LOGIN"),
    ) else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "admin is not configured".to_string(),
        ));
    };
    let login = cookie(headers, SESSION_COOKIE)
        .and_then(|token| verify_session(token, &secret))
        .ok_or((StatusCode::UNAUTHORIZED, "unauthorized".to_string()))?;
    if login == allowed {
        Ok(())
    } else {
        Err((StatusCode::FORBIDDEN, "not authorized".to_string()))
    }
}

#[derive(Serialize)]
struct MeResponse {
    login: String,
}

// Tells the SPA who is signed in (or 401) so it can show the admin or the gate.
async fn auth_me(headers: HeaderMap) -> Response {
    match check_admin(&headers) {
        Ok(()) => Json(MeResponse {
            login: env_nonempty("ADMIN_GITHUB_LOGIN").unwrap_or_default(),
        })
        .into_response(),
        Err((status, _)) => status.into_response(),
    }
}

// Start the OAuth dance: redirect to GitHub with a CSRF state stashed in a
// short-lived cookie.
async fn auth_login(headers: HeaderMap) -> Response {
    let host = match request_host(&headers) {
        Ok(host) => host,
        Err(err) => return err.into_response(),
    };
    let Some(client_id) = env_nonempty("OAUTH_CLIENT_ID") else {
        return (StatusCode::SERVICE_UNAVAILABLE, "auth is not configured").into_response();
    };
    let state = Uuid::new_v4().simple().to_string();
    let redirect_uri = format!("https://{host}/auth/github/callback");
    let authorize = reqwest::Url::parse_with_params(
        "https://github.com/login/oauth/authorize",
        &[
            ("client_id", client_id.as_str()),
            ("redirect_uri", redirect_uri.as_str()),
            ("scope", "read:user"),
            ("state", state.as_str()),
        ],
    )
    .map(|url| url.to_string())
    .unwrap_or_default();

    let mut headers = HeaderMap::new();
    if let Some(value) = cookie_header(STATE_COOKIE, &state, 600) {
        headers.insert(SET_COOKIE, value);
    }
    if let Ok(value) = HeaderValue::from_str(&authorize) {
        headers.insert(LOCATION, value);
    }
    (StatusCode::FOUND, headers).into_response()
}

#[derive(Deserialize)]
struct CallbackQuery {
    #[serde(default)]
    code: String,
    #[serde(default)]
    state: String,
}

// GitHub redirects back here; verify state, exchange the code, and — if the
// login is the admin — set the session cookie.
async fn auth_callback(headers: HeaderMap, Query(query): Query<CallbackQuery>) -> Response {
    let host = match request_host(&headers) {
        Ok(host) => host,
        Err(err) => return err.into_response(),
    };
    let state_ok =
        !query.state.is_empty() && cookie(&headers, STATE_COOKIE) == Some(query.state.as_str());
    if !state_ok {
        return finish_oauth(&host, None, Some("state"));
    }

    let (Some(client_id), Some(client_secret), Some(secret), Some(allowed)) = (
        env_nonempty("OAUTH_CLIENT_ID"),
        env_nonempty("OAUTH_CLIENT_SECRET"),
        env_nonempty("SESSION_SECRET"),
        env_nonempty("ADMIN_GITHUB_LOGIN"),
    ) else {
        return (StatusCode::SERVICE_UNAVAILABLE, "auth is not configured").into_response();
    };

    let Some(login) = github_login(&client_id, &client_secret, &query.code).await else {
        return finish_oauth(&host, None, Some("github"));
    };
    if login != allowed {
        return finish_oauth(&host, None, Some("forbidden"));
    }
    match issue_session(&login, &secret) {
        Some(jwt) => finish_oauth(&host, Some(&jwt), None),
        None => finish_oauth(&host, None, Some("session")),
    }
}

// Clears the state cookie, optionally sets the session cookie, and redirects to
// /admin (with ?error=… on failure so the SPA can explain).
fn finish_oauth(host: &str, session: Option<&str>, error: Option<&str>) -> Response {
    let location = match error {
        Some(reason) => format!("https://{host}/admin?error={reason}"),
        None => format!("https://{host}/admin"),
    };
    let mut headers = HeaderMap::new();
    if let Some(value) = cookie_header(STATE_COOKIE, "", 0) {
        headers.append(SET_COOKIE, value);
    }
    if let Some(jwt) = session {
        if let Some(value) = cookie_header(SESSION_COOKIE, jwt, SESSION_TTL_SECS) {
            headers.append(SET_COOKIE, value);
        }
    }
    if let Ok(value) = HeaderValue::from_str(&location) {
        headers.insert(LOCATION, value);
    }
    (StatusCode::FOUND, headers).into_response()
}

async fn auth_logout() -> Response {
    let mut headers = HeaderMap::new();
    if let Some(value) = cookie_header(SESSION_COOKIE, "", 0) {
        headers.insert(SET_COOKIE, value);
    }
    (StatusCode::OK, headers).into_response()
}

async fn github_login(client_id: &str, client_secret: &str, code: &str) -> Option<String> {
    let client = reqwest::Client::new();

    #[derive(Deserialize)]
    struct TokenResponse {
        access_token: String,
    }
    let token: TokenResponse = client
        .post("https://github.com/login/oauth/access_token")
        .header("Accept", "application/json")
        .form(&[
            ("client_id", client_id),
            ("client_secret", client_secret),
            ("code", code),
        ])
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;

    #[derive(Deserialize)]
    struct GithubUser {
        login: String,
    }
    let user: GithubUser = client
        .get("https://api.github.com/user")
        .header("Authorization", format!("Bearer {}", token.access_token))
        .header("User-Agent", "accept-payments")
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;

    Some(user.login)
}

fn validate_line_items(line_items: &[LineItem]) -> Result<(), ServerError> {
    let ok = !line_items.is_empty()
        && line_items.iter().all(|item| {
            !item.description.trim().is_empty() && item.quantity >= 1 && item.unit_amount_cents >= 0
        })
        && invoice_total(line_items) >= 1;
    if ok {
        Ok(())
    } else {
        Err((
            StatusCode::BAD_REQUEST,
            "line_items must be non-empty with quantity >= 1 and a positive total".to_string(),
        ))
    }
}

async fn create_invoice(
    headers: HeaderMap,
    State(db): State<Db>,
    Json(new): Json<NewInvoice>,
) -> Result<Json<Invoice>, ServerError> {
    check_admin(&headers)?;

    if new.client_name.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "client_name is required".to_string(),
        ));
    }
    validate_line_items(&new.line_items)?;

    let now = now_secs();
    let invoice = Invoice {
        id: format!("inv_{}", Uuid::new_v4().simple()),
        number: db.next_invoice_number().await?,
        status: InvoiceStatus::Open,
        client_name: new.client_name,
        client_email: new.client_email,
        po_number: new.po_number,
        line_items: new.line_items,
        currency: new.currency.unwrap_or_else(|| "usd".to_string()),
        notes: new.notes,
        issued_at: now,
        due_at: now + i64::from(new.due_in_days.unwrap_or(30)) * 86_400,
        created: now,
        paid_at: None,
    };

    db.put_invoice(&invoice).await?;
    Ok(Json(invoice))
}

async fn list_invoices(
    headers: HeaderMap,
    State(db): State<Db>,
) -> Result<Json<Vec<Invoice>>, ServerError> {
    check_admin(&headers)?;
    Ok(Json(db.fetch_invoices().await?))
}

async fn get_invoice(
    headers: HeaderMap,
    State(db): State<Db>,
    Path(id): Path<String>,
) -> Result<Json<Invoice>, ServerError> {
    check_admin(&headers)?;
    db.fetch_invoice(&id)
        .await?
        .map(Json)
        .ok_or((StatusCode::NOT_FOUND, "no invoice with that id".to_string()))
}

async fn update_invoice(
    headers: HeaderMap,
    State(db): State<Db>,
    Path(id): Path<String>,
    Json(update): Json<UpdateInvoice>,
) -> Result<Json<Invoice>, ServerError> {
    check_admin(&headers)?;

    let mut invoice = db
        .fetch_invoice(&id)
        .await?
        .ok_or((StatusCode::NOT_FOUND, "no invoice with that id".to_string()))?;

    // stamp paid_at the first time it's marked paid; clear it on any other status
    invoice.paid_at = match update.status {
        InvoiceStatus::Paid => Some(invoice.paid_at.unwrap_or_else(now_secs)),
        _ => None,
    };
    invoice.status = update.status;

    db.put_invoice(&invoice).await?;
    Ok(Json(invoice))
}

async fn get_settings(
    headers: HeaderMap,
    State(db): State<Db>,
) -> Result<Json<Settings>, ServerError> {
    check_admin(&headers)?;
    Ok(Json(db.fetch_settings().await?))
}

async fn update_settings(
    headers: HeaderMap,
    State(db): State<Db>,
    Json(settings): Json<Settings>,
) -> Result<Json<Settings>, ServerError> {
    check_admin(&headers)?;
    db.put_settings(&settings).await?;
    Ok(Json(settings))
}

// Public, token-gated: the page a client opens to view and pay the invoice. The
// merchant profile (business name + remit-to) comes from admin-managed settings.
async fn public_invoice(
    State(db): State<Db>,
    Path(token): Path<String>,
) -> Result<Json<PublicInvoice>, ServerError> {
    let invoice = db
        .fetch_invoice(&token)
        .await?
        .ok_or((StatusCode::NOT_FOUND, "invoice not found".to_string()))?;
    let settings = db.fetch_settings().await?;

    Ok(Json(PublicInvoice {
        number: invoice.number,
        status: invoice.status,
        total: invoice_total(&invoice.line_items),
        client_name: invoice.client_name,
        po_number: invoice.po_number,
        line_items: invoice.line_items,
        currency: invoice.currency,
        issued_at: invoice.issued_at,
        due_at: invoice.due_at,
        paid_at: invoice.paid_at,
        business_name: settings.business_name,
        remit_to: settings.remit_to,
    }))
}

fn internal_server_error<E: std::error::Error>(err: E) -> ServerError {
    (StatusCode::INTERNAL_SERVER_ERROR, err.to_string())
}

// The web/ SPA is embedded at build time (feature `embed-web`) and served for
// any path the API routes don't claim. Unknown paths return index.html so the
// client-side router can resolve deep links like /success.
#[cfg(feature = "embed-web")]
#[derive(rust_embed::RustEmbed)]
#[folder = "web/dist"]
struct WebAssets;

#[cfg(feature = "embed-web")]
async fn serve_spa(uri: axum::http::Uri) -> axum::response::Response {
    use axum::response::IntoResponse;

    let path = uri.path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };

    match WebAssets::get(path).or_else(|| WebAssets::get("index.html")) {
        Some(file) => {
            let content_type = file.metadata.mimetype().to_owned();
            (
                [(axum::http::header::CONTENT_TYPE, content_type)],
                file.data.into_owned(),
            )
                .into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    // required to enable CloudWatch error logging by the runtime
    tracing::init_default_subscriber();

    // async-stripe's rustls 0.23 needs a process-default CryptoProvider selected;
    // use aws-lc-rs (already pulled by the AWS SDK). Ignore the Err if one is set.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let db = Db::new().await;

    // Set up the API routes
    let posts_api = Router::new()
        .route("/", get(list_posts).post(create_post))
        .route("/{id}", get(get_post).delete(delete_post));
    let app = Router::new()
        .nest("/posts", posts_api)
        .route("/checkout", post(create_checkout))
        .route("/sessions/{id}", get(get_session))
        .route("/payments", get(list_payments))
        .route("/webhooks/stripe", post(stripe_webhook))
        .route("/invoices", post(create_invoice).get(list_invoices))
        .route("/invoices/{id}", get(get_invoice).patch(update_invoice))
        .route("/invoice/{token}", get(public_invoice))
        .route("/settings", get(get_settings).put(update_settings))
        .route("/auth/github/login", get(auth_login))
        .route("/auth/github/callback", get(auth_callback))
        .route("/auth/me", get(auth_me))
        .route("/auth/logout", post(auth_logout));

    // With the `embed-web` feature the built SPA is baked into the binary and
    // served for any non-API path (client routes fall back to index.html).
    #[cfg(feature = "embed-web")]
    let app = app.fallback(serve_spa);

    let app = app.with_state(db);

    run(app).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn item_round_trips_to_post() {
        let item = HashMap::from([
            ("id".to_string(), AttributeValue::N("7".to_string())),
            ("title".to_string(), AttributeValue::S("title".to_string())),
            (
                "content".to_string(),
                AttributeValue::S("content".to_string()),
            ),
            ("published".to_string(), AttributeValue::Bool(true)),
        ]);

        let post = item_to_post(&item).unwrap();
        assert_eq!(post.id, 7);
        assert_eq!(post.title, "title");
        assert_eq!(post.content, "content");
        assert!(post.published);
    }

    #[test]
    fn payment_item_round_trips() {
        let item = HashMap::from([
            (
                "event_id".to_string(),
                AttributeValue::S("evt_1".to_string()),
            ),
            (
                "session_id".to_string(),
                AttributeValue::S("cs_test_1".to_string()),
            ),
            (
                "amount_total".to_string(),
                AttributeValue::N("500".to_string()),
            ),
            ("currency".to_string(), AttributeValue::S("usd".to_string())),
            (
                "created".to_string(),
                AttributeValue::N("1765000000".to_string()),
            ),
        ]);

        let payment = item_to_payment(&item).unwrap();
        assert_eq!(payment.event_id, "evt_1");
        assert_eq!(payment.amount_total, 500);
        assert_eq!(payment.created, 1765000000);

        let incomplete = HashMap::from([(
            "event_id".to_string(),
            AttributeValue::S("evt_2".to_string()),
        )]);
        assert!(item_to_payment(&incomplete).is_none());
    }

    #[test]
    fn card_payment_records_on_completed() {
        assert!(recordable(
            &EventType::CheckoutSessionCompleted,
            &CheckoutSessionPaymentStatus::Paid
        ));
    }

    #[test]
    fn ach_records_only_when_money_lands() {
        // completed fires when the customer commits, before the debit clears
        assert!(!recordable(
            &EventType::CheckoutSessionCompleted,
            &CheckoutSessionPaymentStatus::Unpaid
        ));

        // settlement arrives days later on async_payment_succeeded
        assert!(recordable(
            &EventType::CheckoutSessionAsyncPaymentSucceeded,
            &CheckoutSessionPaymentStatus::Paid
        ));

        assert!(!recordable(
            &EventType::CheckoutSessionAsyncPaymentFailed,
            &CheckoutSessionPaymentStatus::Unpaid
        ));
    }

    #[test]
    fn free_sessions_never_hit_the_ledger() {
        assert!(!recordable(
            &EventType::CheckoutSessionCompleted,
            &CheckoutSessionPaymentStatus::NoPaymentRequired
        ));
    }

    // A real checkout.session.async_payment_succeeded event captured from Stripe
    // via `stripe trigger`. Stripe's fixture exercises SEPA debit, but the event
    // envelope is identical to what us_bank_account ACH emits — the handler keys
    // only on event type, object type, and payment_status, none of which differ
    // by debit network. This guards the seam the unit tests above can't reach:
    // that async-stripe deserializes a live event into EventObject::CheckoutSession
    // with a populated payment_status, exactly as Webhook::construct_event does
    // once the signature checks out.
    #[test]
    fn real_async_payment_event_deserializes_and_records() {
        // Sign the captured fixture with a test secret and run it back through the
        // real verifier — exercising signature check + parse, exactly the path the
        // handler takes once Stripe's signature checks out.
        let body = include_str!("../tests/fixtures/ach_async_payment_succeeded.json");
        let secret = "whsec_test";
        let ts = 1_781_318_961; // the fixture's own `created`, so the timestamp check passes
        let sig = Webhook::generate_test_header(body, secret, Some(ts));
        let event = Webhook::construct_event_with_timestamp(body, &sig, secret, ts)
            .expect("signed event verifies and parses");

        assert_eq!(event.type_, EventType::CheckoutSessionAsyncPaymentSucceeded);

        let EventObject::CheckoutSessionAsyncPaymentSucceeded(session) = event.data.object else {
            panic!("async_payment_succeeded should carry a checkout.session object");
        };
        assert_eq!(session.payment_status, CheckoutSessionPaymentStatus::Paid);
        assert!(recordable(&event.type_, &session.payment_status));
    }

    #[test]
    fn counter_item_is_not_a_post() {
        let counter = HashMap::from([
            ("id".to_string(), AttributeValue::N("0".to_string())),
            ("next_id".to_string(), AttributeValue::N("41".to_string())),
        ]);

        assert!(item_to_post(&counter).is_none());
    }

    #[test]
    fn payment_status_maps_to_stable_strings() {
        assert_eq!(
            payment_status_str(&CheckoutSessionPaymentStatus::Paid),
            "paid"
        );
        assert_eq!(
            payment_status_str(&CheckoutSessionPaymentStatus::Unpaid),
            "unpaid"
        );
    }

    fn sample_invoice() -> Invoice {
        Invoice {
            id: "inv_test".to_string(),
            number: 7,
            status: InvoiceStatus::Open,
            client_name: "Acme Co".to_string(),
            client_email: Some("ap@acme.example".to_string()),
            po_number: Some("PO-42".to_string()),
            line_items: vec![
                LineItem {
                    description: "Consulting".to_string(),
                    quantity: 40,
                    unit_amount_cents: 15_000,
                },
                LineItem {
                    description: "Setup fee".to_string(),
                    quantity: 1,
                    unit_amount_cents: 50_000,
                },
            ],
            currency: "usd".to_string(),
            notes: None,
            issued_at: 1_765_000_000,
            due_at: 1_767_592_000,
            created: 1_765_000_000,
            paid_at: None,
        }
    }

    #[test]
    fn invoice_total_sums_line_items() {
        // 40 * 15000 + 1 * 50000 = 650000
        assert_eq!(invoice_total(&sample_invoice().line_items), 650_000);
    }

    #[test]
    fn invoice_round_trips_through_storage() {
        let invoice = sample_invoice();
        let data = serde_json::to_string(&invoice).unwrap();
        let item = HashMap::from([
            ("id".to_string(), AttributeValue::S(invoice.id.clone())),
            ("data".to_string(), AttributeValue::S(data)),
        ]);

        let back = item_to_invoice(&item).unwrap();
        assert_eq!(back.id, "inv_test");
        assert_eq!(back.number, 7);
        assert_eq!(back.status, InvoiceStatus::Open);
        assert_eq!(back.line_items.len(), 2);
        assert_eq!(invoice_total(&back.line_items), 650_000);
    }

    #[test]
    fn invoice_counter_item_is_not_an_invoice() {
        let counter = HashMap::from([
            ("id".to_string(), AttributeValue::S("counter".to_string())),
            (
                "next_number".to_string(),
                AttributeValue::N("8".to_string()),
            ),
        ]);
        assert!(item_to_invoice(&counter).is_none());
    }

    #[test]
    fn settings_item_is_not_an_invoice() {
        // the settings singleton shares the invoices table; a scan must skip it
        let settings = Settings {
            business_name: Some("Acme LLC".to_string()),
            remit_to: Some("ACH …".to_string()),
        };
        let item = HashMap::from([
            ("id".to_string(), AttributeValue::S("settings".to_string())),
            (
                "data".to_string(),
                AttributeValue::S(serde_json::to_string(&settings).unwrap()),
            ),
        ]);
        assert!(item_to_invoice(&item).is_none());
    }

    #[test]
    fn session_round_trips_and_rejects_tampering() {
        let token = issue_session("octocat", "s3cret").unwrap();
        assert_eq!(verify_session(&token, "s3cret").as_deref(), Some("octocat"));
        // a different signing key is rejected
        assert!(verify_session(&token, "other").is_none());
        // garbage is rejected
        assert!(verify_session("not-a-jwt", "s3cret").is_none());
    }

    #[test]
    fn cookie_is_parsed_from_the_header() {
        let mut headers = HeaderMap::new();
        headers.insert(COOKIE, "a=1; session=abc; b=2".parse().unwrap());
        assert_eq!(cookie(&headers, "session"), Some("abc"));
        assert_eq!(cookie(&headers, "missing"), None);
    }
}
