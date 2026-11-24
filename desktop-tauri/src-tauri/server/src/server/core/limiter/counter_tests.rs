use super::*;

fn stamp(text: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(text)
        .unwrap()
        .timestamp_millis()
}

#[test]
fn fixed_windows_change_at_the_exact_boundary() {
    let window = Window {
        reset: Reset::Fixed,
        seconds: 60,
        starts_at: 10_000,
        ..Default::default()
    };
    assert_eq!(window_bounds(&window, 69_999), (10_000, 70_000));
    assert_eq!(window_bounds(&window, 70_000), (70_000, 130_000));
}

#[test]
fn daily_weekly_and_monthly_windows_use_the_configured_timezone() {
    let now = stamp("2024-03-01T00:00:00+08:00");
    for (reset, start, end) in [
        (
            Reset::Daily,
            "2024-03-01T00:00:00+08:00",
            "2024-03-02T00:00:00+08:00",
        ),
        (
            Reset::Weekly,
            "2024-02-26T00:00:00+08:00",
            "2024-03-04T00:00:00+08:00",
        ),
        (
            Reset::Monthly,
            "2024-03-01T00:00:00+08:00",
            "2024-04-01T00:00:00+08:00",
        ),
    ] {
        let window = Window {
            reset,
            utc_offset_minutes: Some(480),
            ..Default::default()
        };
        assert_eq!(
            window_bounds(&window, now),
            (stamp(start), stamp(end)),
            "{reset:?}"
        );
    }
    let february = Window {
        reset: Reset::Monthly,
        utc_offset_minutes: Some(480),
        ..Default::default()
    };
    assert_eq!(
        window_bounds(&february, now - 1),
        (stamp("2024-02-01T00:00:00+08:00"), now)
    );
}

#[test]
fn rolling_window_expires_out_of_order_events_without_losing_boundary_event() {
    let mut count = Count {
        window: Window {
            reset: Reset::Rolling,
            seconds: 60,
            ..Default::default()
        },
        ..Default::default()
    };
    for (ts, tokens) in [(50_000, 5), (10_000, 1), (40_000, 4)] {
        count.add(Event {
            ts,
            tokens,
            requests: 1,
            model: "MODEL-A".into(),
        });
    }
    count.advance(100_000);
    assert_eq!((count.tokens, count.requests), (9, 2));
    assert_eq!(count.by_model["model-a"].tokens, 9);
    count.advance(100_001);
    assert_eq!((count.tokens, count.requests), (5, 1));
    count.advance(110_001);
    assert_eq!((count.tokens, count.requests), (0, 0));
    assert!(count.events.is_empty());
}

#[test]
fn fixed_window_reset_clears_model_totals() {
    let mut count = Count {
        window: Window {
            reset: Reset::Fixed,
            seconds: 60,
            ..Default::default()
        },
        ..Default::default()
    };
    count.advance(0);
    count.add(Event {
        ts: 10,
        model: "model".into(),
        tokens: 100,
        requests: 1,
    });
    count.advance(60_000);
    assert_eq!((count.tokens, count.requests), (0, 0));
    assert!(count.by_model.is_empty());
}

#[test]
fn duplicate_request_is_counted_once_and_negative_tokens_are_clamped() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    crate::server::db::schema::migrate(&conn).unwrap();
    assert!(
        insert_event(&conn, "account", "request-one", "model", "paid", -1, 100)
            .unwrap()
            .is_some()
    );
    assert!(
        insert_event(&conn, "account", "request-one", "model", "paid", 500, 101)
            .unwrap()
            .is_none()
    );
    let totals: (i64, i64, i64) = conn
        .query_row(
            "SELECT COUNT(*),SUM(tokens),SUM(requests) FROM account_limiter_events",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(totals, (1, 0, 1));
    assert!(insert_event(&conn, "", "request-two", "model", "", 1, 101)
        .unwrap()
        .is_none());
}

/* ─── 滚动窗口恢复时刻（PR #601） ─── */

/// `(过期时刻, 请求数)` → `rolling_release` 吃的三元组（tokens 固定 0）
fn request_events(at: &[(i64, i64)]) -> Vec<(i64, i64, i64)> {
    at.iter().map(|(expire, count)| (*expire, 0, *count)).collect()
}

#[test]
fn a_rolling_window_recovers_when_enough_events_slide_out() {
    let table = request_events(&[(1_000, 5), (2_000, 5), (3_000, 5)]);
    let hit = |value: f64| value >= 10.0;
    // 15 次、阈值 10：一条滑出后剩 10（仍命中），第二条滑出后剩 5 才放行
    assert_eq!(2_000, rolling_release(&table, 15, false, hit));
    // 阈值 15：第一条滑出就放行
    assert_eq!(1_000, rolling_release(&table, 15, false, |value| value >= 15.0));
    // 阈值 1：要等窗口整段滑空
    assert_eq!(3_000, rolling_release(&table, 15, false, |value| value >= 1.0));
}

#[test]
fn an_unhit_or_empty_window_has_no_recovery_moment() {
    assert_eq!(0, rolling_release(&[], 0, false, |_| true));
    // 当前读数本就不命中：没有「恢复时刻」可言，返回 0 让前端不画倒计时
    assert_eq!(0, rolling_release(&request_events(&[(1_000, 1)]), 1, false, |value| value >= 5.0));
}

#[test]
fn tokens_use_their_own_column() {
    let table = vec![(1_000i64, 400i64, 3i64), (2_000, 400, 3)];
    // 阈值 5：按 tokens 扣是 800 → 400 → 0，要等两条都滑出；
    // 若错用 requests 列（6 → 3）则第一条滑出就低于 5、返回 1000，
    // 所以 2000 这个预期同时钉住了「读的是 tokens 列」。
    assert_eq!(2_000, rolling_release(&table, 800, true, |value| value >= 5.0));
}
