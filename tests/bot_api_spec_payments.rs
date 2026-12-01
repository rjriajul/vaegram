//! The payment, gift and upload paths of Bot API mode, driven through the local stub: the Bot API request each
//! friendly method becomes, and what the client makes of the Bot API's answer. Checked against Bot API 10.5
//! (`tools/botapi/spec.json`).
#![cfg(feature = "bot-api")]
mod bot_api_stub;

use std::sync::Arc;

use bot_api_stub::{Call, Stub, chat, number};
use serde_json::{Value, json};
use vaegram::bot_api::Unsupported;
use vaegram::types::{
    AreaPosition, InputInvoice, InputSticker, InputStoryContent, LabeledPrice, LocationAddress, OwnedGift,
    RevenueWithdrawalState, ShippingOption, StoryArea, StoryAreaType, TransactionPartner, Upload,
};

const USER: i64 = 7;
/// A supergroup, Bot API style.
const CHANNEL: i64 = -1_000_000_000_123;
const CONNECTION: &str = "conn";
/// A document file id as the Bot API gives it out; stickers here use it too.
const DOCUMENT: &str = "BQACAgQAAxkBAAIENGfeY4AfRquwTL2LpDrzqvFMVNt_AAL6C87kooIPtf__________HgQ";
const SET: &str = "pack_by_stub_bot";

/// A sticker as the Bot API describes one.
fn sticker() -> Value {
    json!({
        "file_id": DOCUMENT,
        "file_unique_id": "u",
        "type": "regular",
        "width": 512,
        "height": 512,
        "is_animated": false,
        "is_video": false,
        "emoji": "😀",
        "set_name": SET,
        "file_size": 100,
    })
}

/// A stub that answers these methods and leaves the client's own calls to the default answers.
async fn stub_answering(answers: Vec<(&'static str, Value)>) -> Stub {
    Stub::with(
        vec![Vec::new()],
        Arc::new(move |call: &Call| -> Option<Result<Value, Value>> {
            answers.iter().find(|entry| entry.0 == call.method.as_str()).map(|entry| Ok(entry.1.clone()))
        }),
    )
    .await
}

/// A JSON field a multipart request sent as text, read back as JSON.
fn field(body: &Value, key: &str) -> Value {
    serde_json::from_str(body[key].as_str().unwrap_or_else(|| panic!("{key} as a field"))).unwrap()
}

/// The part of the Bot API an error says the request has none of, if it is [`Unsupported`].
fn unsupported(error: &vaegram::Error) -> Option<&'static str> {
    error.downcast_ref::<Unsupported>().map(Unsupported::what)
}

/// The connection a business call is made through: the client fetches it once per connection before the call
/// (`Client::invoke_business`), and the stub's default `true` is not a `BusinessConnection`.
fn business_connection() -> Value {
    json!({
        "id": CONNECTION,
        "user": { "id": USER, "is_bot": false, "first_name": "Ann" },
        "user_chat_id": USER,
        "date": 1_700_000_000,
        "is_enabled": true,
    })
}

/// A page of saved gifts holding this one, with every field the Bot API sends for a regular gift.
fn gift_page(owned_gift_id: &str) -> Value {
    json!({
        "total_count": 1,
        "gifts": [{
            "type": "regular",
            "gift": { "id": "5", "sticker": sticker(), "star_count": 25 },
            "owned_gift_id": owned_gift_id,
            "sender_user": { "id": USER, "is_bot": false, "first_name": "Ann" },
            "send_date": 1_700_000_000,
            "text": "for you",
            "entities": [{ "type": "bold", "offset": 0, "length": 3 }],
            "is_saved": true,
            "can_be_upgraded": true,
            "convert_star_count": 20,
            "prepaid_upgrade_star_count": 15,
            "is_upgrade_separate": true,
            "unique_gift_number": 3,
        }],
    })
}

#[tokio::test]
async fn a_stars_invoice_sends_one_price_and_no_provider() {
    let mut stub = Stub::start(vec![]).await;
    let client = stub.client("bot_api_spec_payments").await;

    let invoice = InputInvoice::new("Pro", "One month of Pro", "order-1", "XTR", [LabeledPrice::new("Pro", 100)]);
    let sent = client.send_invoice(USER, invoice).await.unwrap();
    assert_eq!((sent.id, sent.chat.id), (1000, USER));

    let call = stub.next().await;
    assert_eq!(call.method, "sendInvoice");
    assert_eq!(call.body["chat_id"], json!(USER));
    assert_eq!(call.body["title"], json!("Pro"));
    assert_eq!(call.body["description"], json!("One month of Pro"));
    // The payload goes as the string the Bot API takes, byte for byte.
    assert_eq!(call.body["payload"], json!("order-1"));
    assert_eq!(call.body["currency"], json!("XTR"));
    // Stars amounts are whole Stars, which is the smallest unit of XTR.
    assert_eq!(call.body["prices"], json!([{ "label": "Pro", "amount": 100 }]));
    // A Stars invoice names no provider and carries no provider data.
    assert!(call.body.get("provider_token").is_none());
    assert!(call.body.get("provider_data").is_none());
    assert!(call.body.get("start_parameter").is_none());
}

#[tokio::test]
async fn an_invoice_carries_every_optional_field() {
    let mut stub = Stub::start(vec![]).await;
    let client = stub.client("bot_api_spec_payments").await;

    let invoice = InputInvoice::new(
        "Pro",
        "One month of Pro",
        "order-2",
        "USD",
        [LabeledPrice::new("Pro", 145), LabeledPrice::new("Tax", 10)],
    )
    .provider_token("tok")
    .provider_data(r#"{"a":1}"#)
    .start_parameter("pro")
    .photo("https://example.com/p.jpg", 640, 480)
    .tips(200, [25, 50])
    .need_name()
    .need_phone_number()
    .need_email()
    .need_shipping_address()
    .send_phone_number_to_provider()
    .send_email_to_provider()
    .flexible();
    client.send_invoice(USER, invoice).disable_notification().protect_content().allow_paid_broadcast().await.unwrap();

    let call = stub.next().await;
    assert_eq!(call.method, "sendInvoice");
    assert_eq!(call.body["provider_token"], json!("tok"));
    assert_eq!(call.body["provider_data"], json!(r#"{"a":1}"#));
    assert_eq!(call.body["start_parameter"], json!("pro"));
    assert_eq!(call.body["photo_url"], json!("https://example.com/p.jpg"));
    assert_eq!(call.body["photo_width"], json!(640));
    assert_eq!(call.body["photo_height"], json!(480));
    // The Bot API may leave the photo's byte size out; the invoice has none to give.
    assert!(call.body.get("photo_size").is_none());
    // Tips are in the currency's smallest units and stay whole.
    assert_eq!(call.body["max_tip_amount"], json!(200));
    assert_eq!(call.body["suggested_tip_amounts"], json!([25, 50]));
    for key in [
        "need_name",
        "need_phone_number",
        "need_email",
        "need_shipping_address",
        "send_phone_number_to_provider",
        "send_email_to_provider",
        "is_flexible",
    ] {
        assert_eq!(call.body[key], json!(true), "{key}");
    }
    assert_eq!(call.body["disable_notification"], json!(true));
    assert_eq!(call.body["protect_content"], json!(true));
    assert_eq!(call.body["allow_paid_broadcast"], json!(true));
    assert_eq!(call.body["prices"].as_array().map(Vec::len), Some(2));
}

#[tokio::test]
async fn an_invoice_link_keeps_the_subscription_and_leaves_the_start_parameter() {
    let mut stub = stub_answering(vec![
        ("getBusinessConnection", business_connection()),
        ("createInvoiceLink", json!("https://t.me/$invoice")),
    ])
    .await;
    let client = stub.client("bot_api_spec_payments").await;

    let invoice = InputInvoice::new("Pro", "Monthly Pro", "sub-1", "XTR", [LabeledPrice::new("Pro", 500)])
        .subscription_period(2_592_000)
        .start_parameter("ignored");
    let link = client.create_invoice_link(invoice).business_connection_id(CONNECTION).await.unwrap();
    assert_eq!(link, "https://t.me/$invoice");

    // The connection is fetched first, as `invoke_business` documents; the link is the call after it.
    let call = stub.next_where(|call| call.method == "createInvoiceLink").await;
    assert_eq!(call.body["business_connection_id"], json!(CONNECTION));
    assert_eq!(call.body["currency"], json!("XTR"));
    assert_eq!(call.body["prices"], json!([{ "label": "Pro", "amount": 500 }]));
    // A 30-day subscription is the only period the Bot API takes for Stars.
    assert_eq!(call.body["subscription_period"], json!(2_592_000));
    // A link has no chat to deep-link back to.
    assert!(call.body.get("start_parameter").is_none());
    assert!(call.body.get("chat_id").is_none());
}

#[tokio::test]
async fn shipping_answers_carry_options_or_an_error() {
    let mut stub = Stub::start(vec![]).await;
    let client = stub.client("bot_api_spec_payments").await;

    let option = ShippingOption::new("std", "Standard", [LabeledPrice::new("Shipping", 300)]);
    client.answer_shipping_query(7).shipping_options([option]).await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "answerShippingQuery");
    assert_eq!(
        call.body,
        json!({
            "shipping_query_id": "7",
            "ok": true,
            "shipping_options": [
                { "id": "std", "title": "Standard", "prices": [{ "label": "Shipping", "amount": 300 }] }
            ],
        })
    );

    client.answer_shipping_query(8).error("We don't ship there").await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "answerShippingQuery");
    assert_eq!(call.body, json!({ "shipping_query_id": "8", "ok": false, "error_message": "We don't ship there" }));
}

#[tokio::test]
async fn a_pre_checkout_answer_rejects_with_a_reason() {
    let mut stub = Stub::start(vec![]).await;
    let client = stub.client("bot_api_spec_payments").await;

    client.answer_pre_checkout_query(9).await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "answerPreCheckoutQuery");
    assert_eq!(call.body, json!({ "pre_checkout_query_id": "9", "ok": true }));

    client.answer_pre_checkout_query(10).error("Sold out").await.unwrap();
    let call = stub.next().await;
    // The Bot API requires error_message whenever ok is false.
    assert_eq!(call.body, json!({ "pre_checkout_query_id": "10", "ok": false, "error_message": "Sold out" }));
}

#[tokio::test]
async fn a_refund_and_a_subscription_change_name_their_user_and_charge() {
    let mut stub = Stub::start(vec![]).await;
    let client = stub.client("bot_api_spec_payments").await;

    client.refund_star_payment(USER, "charge-1").await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "refundStarPayment");
    assert_eq!(call.body, json!({ "user_id": USER, "telegram_payment_charge_id": "charge-1" }));

    // Cancelling sets is_canceled; restoring clears it, so the two directions are not swapped.
    client.edit_user_star_subscription(USER, "charge-2", true).await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "editUserStarSubscription");
    assert_eq!(call.body, json!({ "user_id": USER, "telegram_payment_charge_id": "charge-2", "is_canceled": true }));
    client.edit_user_star_subscription(USER, "charge-2", false).await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.body["is_canceled"], json!(false));
}

#[tokio::test]
async fn the_star_balance_keeps_its_sign_and_fraction() {
    let mut stub =
        stub_answering(vec![("getMyStarBalance", json!({ "amount": -12, "nanostar_amount": -500_000_000 }))]).await;
    let client = stub.client("bot_api_spec_payments").await;

    let balance = client.get_my_star_balance().await.unwrap();
    // StarAmount.amount may be negative, and so may its billionths when it is.
    assert_eq!((balance.amount, balance.nanostar_amount), (-12, -500_000_000));
    assert!(!balance.is_ton);
    assert_eq!(stub.next().await.method, "getMyStarBalance");
}

#[tokio::test]
async fn star_transactions_keep_their_amount_payload_and_period() {
    let page = json!({
        "transactions": [
            {
                "id": "t1",
                "amount": 10,
                "nanostar_amount": 250_000_000,
                "date": 1_700_000_000,
                "source": {
                    "type": "user",
                    "transaction_type": "invoice_payment",
                    "user": { "id": USER, "is_bot": false, "first_name": "Ann" },
                    "invoice_payload": "order-1",
                    "subscription_period": 2_592_000,
                },
            },
            {
                "id": "t2",
                "amount": 3,
                "date": 1_700_000_001,
                "receiver": { "type": "chat", "chat": { "id": CHANNEL, "type": "channel", "title": "Shop" } },
            },
        ],
    });
    let mut stub = stub_answering(vec![("getStarTransactions", page)]).await;
    let client = stub.client("bot_api_spec_payments").await;

    let transactions = client.get_star_transactions().limit(8).await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "getStarTransactions");
    // The Bot API pages by a count of transactions, so the first page skips none.
    assert_eq!(call.body, json!({ "offset": 0, "limit": 8 }));

    assert_eq!(transactions.len(), 2);
    assert_eq!((transactions[0].amount.amount, transactions[0].amount.nanostar_amount), (10, 250_000_000));
    match &transactions[0].partner {
        TransactionPartner::User { affiliate, invoice_payload, subscription_period, .. } => {
            assert!(affiliate.is_none());
            assert_eq!(invoice_payload.as_deref(), Some("order-1"));
            assert_eq!(*subscription_period, Some(2_592_000));
        }
        other => panic!("a user partner: {other:?}"),
    }
    // Money out goes to its receiver and counts negative.
    assert_eq!(transactions[1].amount.amount, -3);
    match &transactions[1].partner {
        TransactionPartner::Chat(chat) => assert_eq!(chat.id, CHANNEL),
        other => panic!("a chat partner: {other:?}"),
    }
}

#[tokio::test]
async fn a_fragment_withdrawal_keeps_its_state() {
    // TransactionPartnerFragment.withdrawal_state says whether a payout is pending, done or failed, with its date
    // and link: <https://core.telegram.org/bots/api#transactionpartnerfragment>.
    let page = json!({
        "transactions": [{
            "id": "w1",
            "amount": 100,
            "date": 1_700_000_000,
            "receiver": {
                "type": "fragment",
                "withdrawal_state": {
                    "type": "succeeded",
                    "date": 1_700_000_100,
                    "url": "https://fragment.com/tx/1",
                },
            },
        }],
    });
    let mut stub = stub_answering(vec![("getStarTransactions", page)]).await;
    let client = stub.client("bot_api_spec_payments").await;

    let transactions = client.get_star_transactions().limit(8).await.unwrap();
    stub.next().await;
    let TransactionPartner::Fragment(state) = &transactions[0].partner else {
        panic!("a Fragment partner: {:?}", transactions[0].partner);
    };
    if let Some(RevenueWithdrawalState::Succeeded { date, url, .. }) = state {
        assert_eq!((*date, url.as_str()), (1_700_000_100, "https://fragment.com/tx/1"));
    } else {
        panic!("a succeeded withdrawal: {state:?}");
    }
}

#[tokio::test]
async fn a_paid_broadcast_keeps_its_request_count() {
    // TransactionPartnerTelegramApi.request_count is how many over-limit requests the charge covers.
    let page = json!({
        "transactions": [{
            "id": "a1",
            "amount": 1,
            "date": 1_700_000_000,
            "receiver": { "type": "telegram_api", "request_count": 7 },
        }],
    });
    let mut stub = stub_answering(vec![("getStarTransactions", page)]).await;
    let client = stub.client("bot_api_spec_payments").await;

    let transactions = client.get_star_transactions().limit(8).await.unwrap();
    stub.next().await;
    match &transactions[0].partner {
        TransactionPartner::TelegramApi { request_count, .. } => assert_eq!(*request_count, 7),
        other => panic!("a Telegram API partner: {other:?}"),
    }
}

#[tokio::test]
async fn an_affiliate_program_commission_names_its_sponsor() {
    // TransactionPartnerAffiliateProgram carries the sponsoring bot and the rate it paid.
    let page = json!({
        "transactions": [{
            "id": "f1",
            "amount": 5,
            "date": 1_700_000_000,
            "source": {
                "type": "affiliate_program",
                "sponsor_user": { "id": USER, "is_bot": true, "first_name": "Sponsor" },
                "commission_per_mille": 50,
            },
        }],
    });
    let mut stub = stub_answering(vec![("getStarTransactions", page)]).await;
    let client = stub.client("bot_api_spec_payments").await;

    let transactions = client.get_star_transactions().limit(8).await.unwrap();
    stub.next().await;
    match &transactions[0].partner {
        TransactionPartner::AffiliateProgram { sponsor_user, commission_per_mille, .. } => {
            let sponsor = sponsor_user.as_ref().unwrap_or_else(|| panic!("the sponsoring bot"));
            assert_eq!((sponsor.id, *commission_per_mille), (USER, 50));
        }
        other => panic!("an affiliate program partner: {other:?}"),
    }
}

#[tokio::test]
async fn an_affiliate_program_commission_without_a_sponsor_keeps_its_rate() {
    // TransactionPartnerAffiliateProgram leaves `sponsor_user` optional but `commission_per_mille` required
    // (tools/botapi/spec.json), so a commission with only the rate is still a commission.
    let page = json!({
        "transactions": [{
            "id": "f2",
            "amount": 5,
            "date": 1_700_000_000,
            "source": { "type": "affiliate_program", "commission_per_mille": 50 },
        }],
    });
    let mut stub = stub_answering(vec![("getStarTransactions", page)]).await;
    let client = stub.client("bot_api_spec_payments").await;

    let transactions = client.get_star_transactions().limit(8).await.unwrap();
    stub.next().await;
    match &transactions[0].partner {
        TransactionPartner::AffiliateProgram { sponsor_user, commission_per_mille, .. } => {
            assert!(sponsor_user.is_none());
            assert_eq!(*commission_per_mille, 50);
        }
        other => panic!("an affiliate program partner: {other:?}"),
    }
}

#[tokio::test]
async fn a_sale_through_an_affiliate_keeps_the_commission() {
    // TransactionPartnerUser.affiliate says what an affiliate earned on the sale.
    let page = json!({
        "transactions": [{
            "id": "s1",
            "amount": 100,
            "date": 1_700_000_000,
            "source": {
                "type": "user",
                "transaction_type": "invoice_payment",
                "user": { "id": USER, "is_bot": false, "first_name": "Ann" },
                "invoice_payload": "order-1",
                "affiliate": {
                    "affiliate_user": { "id": 8, "is_bot": false, "first_name": "Aff" },
                    "commission_per_mille": 50,
                    "amount": 5,
                },
            },
        }],
    });
    let mut stub = stub_answering(vec![("getStarTransactions", page)]).await;
    let client = stub.client("bot_api_spec_payments").await;

    let transactions = client.get_star_transactions().limit(8).await.unwrap();
    stub.next().await;
    match &transactions[0].partner {
        TransactionPartner::User { affiliate, .. } => {
            let info = affiliate.as_ref().unwrap_or_else(|| panic!("the affiliate commission"));
            assert_eq!((info.commission_per_mille, info.amount.amount), (50, 5));
            assert_eq!(info.affiliate.id, 8);
        }
        other => panic!("a user partner: {other:?}"),
    }
}

#[tokio::test]
async fn the_gift_shop_lists_prices_limits_and_colors() {
    let gifts = json!({
        "gifts": [
            {
                "id": "5170233102089322756",
                "sticker": sticker(),
                "star_count": 25,
                "upgrade_star_count": 15,
                "is_premium": true,
                "has_colors": true,
                "total_count": 100,
                "remaining_count": 3,
                "personal_total_count": 2,
                "personal_remaining_count": 1,
                "background": { "center_color": 1, "edge_color": 2, "text_color": 3 },
                "unique_gift_variant_count": 7,
                "publisher_chat": { "id": CHANNEL, "type": "channel", "title": "Shop" },
            },
            { "id": "5", "sticker": sticker(), "star_count": 10, "total_count": 10, "remaining_count": 0 },
            { "id": "6", "sticker": sticker(), "star_count": 10, "total_count": 10 },
        ],
    });
    let mut stub = stub_answering(vec![("getAvailableGifts", gifts)]).await;
    let client = stub.client("bot_api_spec_payments").await;

    let gifts = client.get_available_gifts().await.unwrap();
    assert_eq!(stub.next().await.method, "getAvailableGifts");
    assert_eq!(gifts.len(), 3);

    let gift = &gifts[0];
    assert_eq!(gift.id, 5_170_233_102_089_322_756);
    assert_eq!((gift.star_count, gift.upgrade_star_count), (25, Some(15)));
    assert!(gift.is_premium && gift.has_colors && gift.is_limited);
    assert_eq!((gift.total_count, gift.remaining_count), (Some(100), Some(3)));
    assert_eq!((gift.personal_total_count, gift.personal_remaining_count), (Some(2), Some(1)));
    assert_eq!(gift.unique_gift_variant_count, Some(7));
    assert!(!gift.is_sold_out);
    assert_eq!(gift.publisher_chat.as_ref().map(|c| c.id), Some(CHANNEL));
    let background = gift.background.as_ref().expect("a background");
    assert_eq!((background.center_color, background.edge_color, background.text_color), (1, 2, 3));

    // A gift with no copies left is limited and sold out.
    let sold_out = &gifts[1];
    assert!(sold_out.is_limited && sold_out.is_sold_out);
    assert_eq!(sold_out.remaining_count, Some(0));
    assert_eq!(sold_out.upgrade_star_count, None);

    // Either count alone still marks the gift limited (tools/botapi/spec.json, Gift.total_count).
    let one_count = &gifts[2];
    assert!(one_count.is_limited);
    assert_eq!(one_count.total_count, Some(10));
    // The Bot API sent no `remaining_count`; the bridge mirrors `total_count` into it, so nothing is sold out.
    assert_eq!(one_count.remaining_count, Some(10));
    assert!(!one_count.is_sold_out);
}

#[tokio::test]
async fn a_unique_gift_keeps_its_model_symbol_and_backdrop() {
    let answer = json!({
        "gift_id": "5",
        "base_name": "Plush Pepe",
        "name": "PlushPepe-3",
        "number": 3,
        "model": { "name": "Model", "sticker": sticker(), "rarity_per_mille": 10 },
        "symbol": { "name": "Symbol", "sticker": sticker(), "rarity_per_mille": 20 },
        "backdrop": {
            "name": "Backdrop",
            "colors": { "center_color": 1, "edge_color": 2, "symbol_color": 3, "text_color": 4 },
            "rarity_per_mille": 30,
        },
        "is_burned": true,
        "publisher_chat": { "id": CHANNEL, "type": "channel", "title": "Shop" },
    });
    let mut stub = stub_answering(vec![("getUniqueGift", answer)]).await;
    let client = stub.client("bot_api_spec_payments").await;

    let unique = client.get_unique_gift("PlushPepe-3").await.unwrap();
    let call = stub.next().await;
    assert_eq!((call.method.as_str(), &call.body), ("getUniqueGift", &json!({ "name": "PlushPepe-3" })));
    assert_eq!((unique.gift_id, unique.number), (5, 3));
    assert_eq!((unique.base_name.as_str(), unique.name.as_str()), ("Plush Pepe", "PlushPepe-3"));
    assert_eq!(unique.model.as_ref().map(|m| m.name.as_str()), Some("Model"));
    assert_eq!(unique.symbol.as_ref().map(|s| s.name.as_str()), Some("Symbol"));
    assert!(unique.is_burned);
    assert_eq!(unique.publisher_chat.as_ref().map(|c| c.id), Some(CHANNEL));
    let backdrop = unique.backdrop.as_ref().expect("a backdrop");
    assert_eq!((backdrop.center_color, backdrop.edge_color, backdrop.symbol_color, backdrop.text_color), (1, 2, 3, 4));
}

#[tokio::test]
async fn a_saved_gift_keeps_its_sender_text_and_stars() {
    let mut stub = stub_answering(vec![("getUserGifts", gift_page("42"))]).await;
    let client = stub.client("bot_api_spec_payments").await;

    let gifts = client.get_user_gifts(USER).limit(5).await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "getUserGifts");
    assert_eq!(call.body["user_id"], json!(USER));
    assert_eq!(call.body["limit"], json!(5));
    // The first request starts at the beginning, which the Bot API takes as no offset at all.
    assert!(call.body.get("offset").is_none());

    assert_eq!(gifts.len(), 1);
    let OwnedGift::Regular(gift) = &gifts[0] else { panic!("a regular gift") };
    assert_eq!(gift.owned_gift_id.as_deref(), Some("42"));
    assert_eq!(gift.sender_user.as_ref().map(|u| u.id), Some(USER));
    assert_eq!(gift.send_date, 1_700_000_000);
    assert_eq!(gift.text.as_deref(), Some("for you"));
    assert_eq!(gift.entities.as_ref().map(Vec::len), Some(1));
    assert!(gift.is_saved && !gift.is_private && gift.can_be_upgraded && gift.is_upgrade_separate);
    assert_eq!((gift.convert_star_count, gift.prepaid_upgrade_star_count), (Some(20), Some(15)));
    assert_eq!(gift.unique_gift_number, Some(3));
    assert_eq!(gift.gift.star_count, 25);
}

#[tokio::test]
async fn gifts_are_listed_for_a_user_a_chat_or_a_business_account() {
    let mut stub = stub_answering(vec![
        ("getUserGifts", gift_page("42")),
        ("getChatGifts", gift_page("42")),
        ("getBusinessConnection", business_connection()),
        ("getBusinessAccountGifts", gift_page("42")),
    ])
    .await;
    let client = stub.client("bot_api_spec_payments").await;

    let gifts = client.get_user_gifts(USER).exclude_unique().limit(5).await.unwrap();
    assert_eq!(gifts.len(), 1);
    let call = stub.next().await;
    assert_eq!(call.method, "getUserGifts");
    assert_eq!(call.body["exclude_unique"], json!(true));

    let gifts = client.get_chat_gifts(CHANNEL).exclude_saved().limit(5).await.unwrap();
    assert_eq!(gifts.len(), 1);
    let call = stub.next().await;
    assert_eq!(call.method, "getChatGifts");
    assert_eq!((&call.body["chat_id"], &call.body["exclude_saved"]), (&json!(CHANNEL), &json!(true)));

    client.get_business_account_gifts(CONNECTION).limit(5).await.unwrap();
    // The connection is fetched before the gifts, as `invoke_business` documents.
    let call = stub.next_where(|call| call.method == "getBusinessAccountGifts").await;
    assert_eq!(call.method, "getBusinessAccountGifts");
    assert_eq!(call.body["business_connection_id"], json!(CONNECTION));

    // getUserGifts has no exclude_unsaved, unlike getChatGifts: the bridge refuses instead of dropping the filter.
    let error = client.get_user_gifts(USER).exclude_unsaved().limit(5).await.unwrap_err();
    assert_eq!(unsupported(&error), Some("leaving out a user's saved or unsaved gifts"));
}

#[tokio::test]
async fn a_business_gift_keeps_the_id_the_bot_api_gave() {
    let id = format!("{CHANNEL}_77");
    let mut stub = stub_answering(vec![
        ("getBusinessConnection", business_connection()),
        ("getBusinessAccountGifts", gift_page(&id)),
    ])
    .await;
    let client = stub.client("bot_api_spec_payments").await;

    let gifts = client.get_business_account_gifts(CONNECTION).limit(5).await.unwrap();
    // The connection is fetched before the gifts, as `invoke_business` documents.
    stub.next_where(|call| call.method == "getBusinessAccountGifts").await;
    let OwnedGift::Regular(gift) = &gifts[0] else { panic!("a regular gift") };
    // owned_gift_id is the id the bot passes back to convertGiftToStars, upgradeGift and transferGift, so it must
    // come back exactly as the Bot API sent it.
    assert_eq!(gift.owned_gift_id.as_deref(), Some(id.as_str()));
}

#[tokio::test]
async fn a_gift_goes_to_a_user_or_a_channel() {
    let mut stub = Stub::start(vec![]).await;
    let client = stub.client("bot_api_spec_payments").await;

    client.send_gift(USER, 5).text("for you").pay_for_upgrade().await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "sendGift");
    assert_eq!(call.body, json!({ "user_id": USER, "gift_id": "5", "pay_for_upgrade": true, "text": "for you" }));

    // A channel takes the gift by chat_id, not user_id; the gift id is a string either way.
    client.send_gift(CHANNEL, 6).text("hi").await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.body, json!({ "chat_id": CHANNEL, "gift_id": "6", "text": "hi" }));
}

#[tokio::test]
async fn premium_is_priced_by_its_months() {
    let mut stub = Stub::start(vec![]).await;
    let client = stub.client("bot_api_spec_payments").await;

    client.gift_premium_subscription(USER, 3).text("enjoy").await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "giftPremiumSubscription");
    assert_eq!(call.body, json!({ "user_id": USER, "month_count": 3, "star_count": 1000, "text": "enjoy" }));

    client.gift_premium_subscription(USER, 12).await.unwrap();
    let call = stub.next().await;
    assert_eq!((&call.body["month_count"], &call.body["star_count"]), (&json!(12), &json!(2500)));

    // The Bot API fixes the three lengths and their prices; any other length fails before paying.
    let error = client.gift_premium_subscription(USER, 9).await.unwrap_err();
    assert!(matches!(error, vaegram::Error::InvalidArgument(_)), "{error:?}");
}

#[tokio::test]
async fn an_uploaded_sticker_names_its_format() {
    let answer = json!({ "file_id": DOCUMENT, "file_unique_id": "u", "file_size": 4 });
    let mut stub = stub_answering(vec![("uploadStickerFile", answer)]).await;
    let client = stub.client("bot_api_spec_payments").await;

    for (name, format) in [("dance.tgs", "animated"), ("clip.webm", "video"), ("cat.webp", "static")] {
        let document = client.upload_sticker_file(USER, Upload::bytes(name, b"file")).await.unwrap();
        assert!(!document.file_id.is_empty());
        let call = stub.next().await;
        assert_eq!(call.method, "uploadStickerFile");
        assert_eq!(number(&call.body["user_id"]), USER);
        // The format follows the file's extension, as the Bot API requires it to match the bytes.
        assert_eq!(call.body["sticker_format"], json!(format), "{name}");
        assert_eq!((call.files[0].field.as_str(), call.files[0].filename.as_str()), ("sticker", name));
    }
}

#[tokio::test]
async fn a_sticker_already_on_telegram_goes_with_its_own_format() {
    let set = json!({
        "name": SET,
        "title": "Pack",
        "sticker_type": "regular",
        "stickers": [{
            "file_id": DOCUMENT,
            "file_unique_id": "u",
            "type": "regular",
            "width": 512,
            "height": 512,
            "is_animated": false,
            "is_video": true,
            "emoji": "🔥",
            "set_name": SET,
            "file_size": 100,
        }],
    });
    let mut stub = stub_answering(vec![("getStickerSet", set), ("addStickerToSet", json!(true))]).await;
    let client = stub.client("bot_api_spec_payments").await;

    let set = client.get_sticker_set(SET).await.unwrap();
    let sticker = set.stickers.first().cloned().expect("a sticker");
    assert!(sticker.is_video, "the stub's sticker is a video");

    // InputSticker.format must be the file's own format: "video" for a WEBM sticker.
    // <https://core.telegram.org/bots/api#inputsticker>
    client.add_sticker_to_set(USER, SET, InputSticker::existing(&sticker, "🔥")).await.unwrap();
    let call = stub.next_where(|call| call.method == "addStickerToSet").await;
    assert_eq!(call.body["sticker"]["format"], json!("video"));
    assert!(call.body["sticker"]["sticker"].as_str().is_some_and(|id| !id.is_empty()));
}

#[tokio::test]
async fn a_story_carries_its_areas_caption_and_flags() {
    let answer = json!({ "chat": chat(USER), "id": 9 });
    let mut stub = stub_answering(vec![("postStory", answer)]).await;
    let client = stub.client("bot_api_spec_payments").await;

    let address = LocationAddress::new("DE").city("Berlin");
    let areas = [
        StoryArea::new(AreaPosition::new(10.0, 20.0, 30.0, 40.0), StoryAreaType::location(52.5, 13.4, Some(address))),
        StoryArea::new(AreaPosition::new(11.0, 21.0, 31.0, 41.0), StoryAreaType::weather(12.5, "☀️", 0x1122_3344)),
        StoryArea::new(AreaPosition::new(12.0, 22.0, 32.0, 42.0), StoryAreaType::unique_gift("PlushPepe-3")),
    ];
    let content = InputStoryContent::photo(Upload::bytes("story.jpg", b"jpeg"));
    let story = client
        .post_business_story(CONNECTION, content, 86_400)
        .caption("Look")
        .areas(areas)
        .protect_content()
        .await
        .unwrap();
    assert_eq!((story.id, story.chat.id), (9, USER));
    assert_eq!(story.caption.as_deref(), Some("Look"));

    let call = stub.next().await;
    assert_eq!(call.method, "postStory");
    assert_eq!(call.body["business_connection_id"], json!(CONNECTION));
    assert_eq!(number(&call.body["active_period"]), 86_400);
    assert_eq!(call.body["protect_content"], json!("true"));
    assert_eq!(field(&call.body, "content"), json!({ "type": "photo", "photo": "attach://file0" }));
    assert_eq!(call.files[0].filename, "story.jpg");

    let areas = field(&call.body, "areas");
    assert_eq!(areas.as_array().map(Vec::len), Some(3));
    assert_eq!(areas[0]["position"]["x_percentage"], json!(10.0));
    assert_eq!(areas[0]["position"]["rotation_angle"], json!(0.0));
    assert_eq!(areas[0]["type"]["type"], json!("location"));
    assert_eq!((&areas[0]["type"]["latitude"], &areas[0]["type"]["longitude"]), (&json!(52.5), &json!(13.4)));
    assert_eq!(areas[0]["type"]["address"]["city"], json!("Berlin"));
    assert_eq!(
        areas[1]["type"],
        json!({ "type": "weather", "temperature": 12.5, "emoji": "☀️", "background_color": 0x1122_3344 })
    );
    assert_eq!(areas[2]["type"], json!({ "type": "unique_gift", "name": "PlushPepe-3" }));
}

#[tokio::test]
async fn dropping_a_set_thumbnail_sends_a_static_format() {
    let set = json!({ "name": SET, "title": "Pack", "sticker_type": "regular", "stickers": [sticker()] });
    let mut stub = stub_answering(vec![("getStickerSet", set), ("setStickerSetThumbnail", json!(true))]).await;
    let client = stub.client("bot_api_spec_payments").await;

    client.set_sticker_set_thumbnail(SET, USER, None).await.unwrap();
    let call = stub.next().await;
    assert_eq!(call.method, "setStickerSetThumbnail");
    // The Bot API always wants a format; a dropped thumbnail takes the static one and no file.
    assert_eq!((&call.body["name"], &call.body["format"]), (&json!(SET), &json!("static")));
    assert_eq!(call.body["user_id"], json!(USER));
    assert!(call.files.is_empty());
    assert!(call.body.get("thumbnail").is_none());
}
