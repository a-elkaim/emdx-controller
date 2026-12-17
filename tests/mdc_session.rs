//! MDC client against the mock display (real TLS, real framing).

mod common;

use std::time::Duration;

use common::Behavior;
use emdx_controller::mdc::{cmd, Device, MdcError};

fn device(port: u16, pin: &str) -> Device {
    Device::new("127.0.0.1", pin).with_port(port)
}

#[tokio::test]
async fn authenticates_and_reads_status() {
    let mock = common::start("123456", Behavior::Normal).await;
    let mut s = device(mock.port, "123456")
        .connect(Duration::from_secs(5))
        .await
        .unwrap();

    let battery = s.battery().await.unwrap();
    assert_eq!(battery.level, 77);
    assert!(battery.present && battery.healthy && !battery.charging);
    assert_eq!(s.serial_number().await.unwrap(), "SN123");
    assert_eq!(s.device_name().await.unwrap(), "Mock EMDX");
    assert_eq!(s.software_version().await.unwrap(), "T-EMDX-1.0");
    assert_eq!(s.power_state().await, None, "EMDX NAKs the power query");
    assert_eq!(s.network_standby().await, Some(true));
    s.close().await;

    assert_eq!(mock.sent(cmd::BATTERY), vec![vec![0x73]]);
}

#[tokio::test]
async fn sends_power_standby_timer_and_content_commands() {
    let mock = common::start("0000", Behavior::NoDownload).await;
    let mut s = device(mock.port, "0000")
        .connect(Duration::from_secs(5))
        .await
        .unwrap();
    s.set_network_standby(false).await.unwrap();
    s.set_on_timer(true, 0x02, 7, 45).await.unwrap();
    s.set_content_download("http://10.0.0.2:3001/x/content.json")
        .await
        .unwrap();
    s.set_power(false).await.unwrap();
    s.close().await;

    let cmds = mock.commands();
    assert_eq!(cmds[0], (cmd::NETWORK_STANDBY, vec![0x00]));
    assert_eq!(cmds[1], (cmd::ON_TIMER, vec![1, 2, 7, 45, 1]));
    assert_eq!(cmds[2].0, cmd::CONTENT_DOWNLOAD);
    assert_eq!(&cmds[2].1[..3], &[0x53, 0x80, 35]);
    assert_eq!(&cmds[2].1[3..], b"http://10.0.0.2:3001/x/content.json");
    assert_eq!(cmds[3], (cmd::POWER, vec![0x00]));
}

#[tokio::test]
async fn wrong_pin_is_reported() {
    let mock = common::start("123456", Behavior::Normal).await;
    let err = device(mock.port, "654321")
        .connect(Duration::from_secs(5))
        .await
        .err()
        .unwrap();
    assert!(matches!(err, MdcError::AuthFailed(_)));
    assert_eq!(err.to_string(), "Authentication Failed: Incorrect PIN");
}

#[tokio::test]
async fn unanswered_command_times_out() {
    let mock = common::start("1", Behavior::Silent).await;
    let mut s = device(mock.port, "1")
        .with_command_timeout(Duration::from_millis(300))
        .connect(Duration::from_secs(5))
        .await
        .unwrap();
    let err = s.serial_number().await.unwrap_err();
    assert!(matches!(err, MdcError::Timeout(_)), "{err}");
}

#[tokio::test]
async fn connect_timeout_when_nothing_answers() {
    // A listener that accepts but never greets
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _held = listener.accept().await;
        tokio::time::sleep(Duration::from_secs(10)).await;
    });
    let err = device(port, "1")
        .connect(Duration::from_millis(300))
        .await
        .err()
        .unwrap();
    assert!(err.to_string().contains("timed out"), "{err}");
}

#[tokio::test]
async fn refused_connection_is_an_io_error() {
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    // Windows retries a refused connection for ~2 s before failing it, even locally
    let err = device(port, "1")
        .connect(Duration::from_secs(10))
        .await
        .err()
        .unwrap();
    assert!(matches!(err, MdcError::Io(_)), "{err}");
}

#[tokio::test]
async fn push_content_sends_the_url_and_changes_no_setting() {
    let mock = common::start("1", Behavior::NoDownload).await;
    let switched = device(mock.port, "1")
        .push_content("http://10.0.0.2/c.json")
        .await
        .unwrap();
    // Already on the mobile content player: only read, not set
    assert!(!switched);
    let cmds = mock.commands();
    assert_eq!(cmds[0], (cmd::CONTENT_DOWNLOAD, vec![0x81]));
    assert_eq!(cmds[1].0, cmd::CONTENT_DOWNLOAD);
    assert_eq!(&cmds[1].1[3..], b"http://10.0.0.2/c.json");
    assert_eq!(cmds.len(), 2, "{cmds:?}");
}

#[tokio::test]
async fn push_content_selects_the_mobile_player_when_needed() {
    // A display left on the USB content player
    let mock = common::start("1", Behavior::UsbPlayer).await;
    let switched = device(mock.port, "1")
        .push_content("http://10.0.0.2/c.json")
        .await
        .unwrap();
    assert!(switched);
    let cmds = mock.commands();
    assert_eq!(
        cmds[1],
        (cmd::CONTENT_DOWNLOAD, vec![0x81, 4]),
        "MobileCMS selected"
    );
    assert_eq!(&cmds[2].1[3..], b"http://10.0.0.2/c.json");
    assert!(!cmds.iter().any(|(c, _)| *c == cmd::NETWORK_STANDBY));
}

#[tokio::test]
async fn sleep_sends_only_the_power_command_like_the_app() {
    let mock = common::start("1", Behavior::Normal).await;
    device(mock.port, "1").power_off().await.unwrap();
    // Reads network standby and the network to say what can wake it, changes nothing
    let before = device(mock.port, "1").sleep_now().await.unwrap();
    assert_eq!(before.network_standby, Some(true));
    let cmds = mock.commands();
    assert_eq!(cmds.first(), Some(&(cmd::POWER, vec![0x00])));
    assert_eq!(cmds.last(), Some(&(cmd::POWER, vec![0x00])));
    // In between, reads only: a command and at most its sub-command, no value set
    for (c, data) in &cmds[1..cmds.len() - 1] {
        assert!(data.len() <= 1, "not a read: {c:#04X} {data:02X?}");
    }
    assert!(cmds.contains(&(cmd::NETWORK_STANDBY, vec![])));
}

#[tokio::test]
async fn one_shot_helpers_report_errors() {
    let mock = common::start("123456", Behavior::Normal).await;
    let err = device(mock.port, "000000").power_off().await.unwrap_err();
    assert!(matches!(err, MdcError::AuthFailed(_)));
    let err = device(mock.port, "123456")
        .push_content("")
        .await
        .unwrap_err();
    assert!(matches!(err, MdcError::InvalidArgument(_)));
}

#[tokio::test]
async fn sends_settings_and_reset_commands() {
    use emdx_controller::mdc::{sub, ResetKind, SleepTime, StorageKind};
    let mock = common::start("123456", Behavior::NoDownload).await;
    let mut s = device(mock.port, "123456")
        .connect(Duration::from_secs(5))
        .await
        .unwrap();
    s.set_sleep_time(SleepTime::Minutes(30)).await.unwrap();
    s.set_daily_refresh(Some((23, 5))).await.unwrap();
    s.set_portrait(true).await.unwrap();
    s.empty_storage(StorageKind::Files).await.unwrap();
    s.turn_on_ble(2000).await.unwrap();
    assert!(s.reset(ResetKind::Settings).await.unwrap(), "acknowledged");
    assert!(s.reset(ResetKind::All).await.unwrap());
    s.close().await;

    let cmds = mock.commands();
    assert_eq!(cmds[0], (cmd::SLEEP_TIME, vec![sub::SLEEP_TIME, 9]));
    assert_eq!(
        cmds[1],
        (cmd::BATTERY, vec![sub::DAILY_REFRESH, 0x80, 2, 23, 5])
    );
    assert_eq!(cmds[2], (cmd::ORIENTATION, vec![sub::ORIENTATION, 1]));
    assert_eq!(cmds[3], (cmd::BATTERY, vec![sub::EMPTY_STORAGE, 0, 0]));
    // Same bytes as the ePaper app's MDCTurnOnBLE.Set(2000)
    assert_eq!(
        cmds[4],
        (cmd::BLUETOOTH, vec![0x10, 0x00, 3, 0x07, 0xD0, 0xD2])
    );
    assert_eq!(cmds[5], (cmd::RESET_CONTROL, vec![2]));
    assert_eq!(cmds[6], (cmd::RESET_CONTROL, vec![3]));
}

#[tokio::test]
async fn sends_the_background_color_like_the_app() {
    use emdx_controller::mdc::{bg_color, sub};
    let mock = common::start("123456", Behavior::Normal).await;
    let mut s = device(mock.port, "123456")
        .connect(Duration::from_secs(5))
        .await
        .unwrap();

    // A query first: a display that was never asked shows white
    assert_eq!(s.background_color().await.unwrap(), bg_color::WHITE);
    // The app's MDCBackgroundColorCommand.Set(green): `AA 21 00 03 90 00 03 B7`
    s.set_background_color(bg_color::GREEN).await.unwrap();
    assert_eq!(s.background_color().await.unwrap(), bg_color::GREEN);
    s.close().await;

    assert_eq!(
        mock.sent(cmd::SCREEN),
        vec![
            vec![sub::BG_COLOR],
            vec![sub::BG_COLOR, 0x00, bg_color::GREEN],
            vec![sub::BG_COLOR],
        ]
    );
}

#[tokio::test]
async fn refuses_background_colors_the_app_does_not_know() {
    use emdx_controller::mdc::bg_color;
    let mock = common::start("123456", Behavior::Normal).await;
    let mut s = device(mock.port, "123456")
        .connect(Duration::from_secs(5))
        .await
        .unwrap();
    // The app's own parser knows only 0..=5, so emdx sends nothing else
    for value in [bg_color::YELLOW + 1, 200] {
        let err = s.set_background_color(value).await.unwrap_err();
        assert!(matches!(err, MdcError::InvalidArgument(_)), "{err}");
    }
    s.close().await;
    assert!(mock.sent(cmd::SCREEN).is_empty(), "nothing was sent");
}

#[tokio::test]
async fn an_unconfirmed_reset_is_not_an_error() {
    use emdx_controller::mdc::ResetKind;
    // A display that restarts without replying
    let mock = common::start("123456", Behavior::Silent).await;
    let mut s = device(mock.port, "123456")
        .with_command_timeout(Duration::from_millis(300))
        .connect(Duration::from_secs(5))
        .await
        .unwrap();
    assert!(
        !s.reset(ResetKind::All).await.unwrap(),
        "sent, not confirmed"
    );
}

#[tokio::test]
async fn changed_pin_is_needed_from_the_next_session() {
    let mock = common::start("123456", Behavior::Normal).await;
    let mut s = device(mock.port, "123456")
        .connect(Duration::from_secs(5))
        .await
        .unwrap();
    s.set_pin("654321").await.unwrap();
    s.close().await;
    // The app's frame: 1B 87 then the digits as text
    assert_eq!(mock.sent(cmd::BATTERY).last().unwrap(), b"\x87654321");

    let new = device(mock.port, "654321")
        .connect(Duration::from_secs(5))
        .await;
    assert!(new.is_ok(), "the new PIN logs in");
    new.unwrap().close().await;
    let old = device(mock.port, "123456")
        .connect(Duration::from_secs(5))
        .await;
    assert!(
        matches!(old, Err(MdcError::AuthFailed(_))),
        "the old PIN is refused"
    );
}

#[tokio::test]
async fn reads_and_switches_poe_plus_like_the_app() {
    use emdx_controller::mdc::sub;
    let mock = common::start("123456", Behavior::Normal).await;
    let mut s = device(mock.port, "123456")
        .connect(Duration::from_secs(5))
        .await
        .unwrap();
    assert!(s.wired().await.unwrap(), "network setting 0 is wired");
    assert!(!s.poe_plus().await.unwrap());
    // The app's MDCPOEPlus.Set(true): `AA 1B 00 02 71 01 8F`
    assert!(s.set_poe_plus(true).await.unwrap());
    assert!(!s.set_poe_plus(false).await.unwrap());
    s.close().await;
    assert_eq!(
        mock.sent(cmd::BATTERY),
        vec![
            vec![sub::NETWORK_SETTING],
            vec![sub::POE_PLUS],
            vec![sub::POE_PLUS, 1],
            vec![sub::POE_PLUS, 0],
        ]
    );
}

#[tokio::test]
async fn the_factory_menu_is_only_read() {
    let mock = common::start("123456", Behavior::Normal).await;
    let mut s = device(mock.port, "123456")
        .connect(Duration::from_secs(5))
        .await
        .unwrap();
    s.factory_menu_read("0:1:2:0").await.unwrap();
    s.factory_menu_read("7:1:1:0").await.unwrap();
    // Setting or executing an item never leaves emdx
    for q in ["7:2:2:0", "7:2:1:5", "0:1:2", "a:1:2:0", ""] {
        assert!(
            matches!(
                s.factory_menu_read(q).await,
                Err(MdcError::InvalidArgument(_))
            ),
            "{q:?}"
        );
    }
    s.close().await;
    let sent: Vec<String> = mock
        .sent(cmd::TERMS)
        .iter()
        .map(|d| String::from_utf8_lossy(&d[1..]).into_owned())
        .collect();
    assert_eq!(sent, ["0:1:2:0", "7:1:1:0"]);
}

#[tokio::test]
async fn factory_resets_through_the_factory_menu_like_the_app() {
    use emdx_controller::mdc::sub;
    let mock = common::start("123456", Behavior::Normal).await;
    let mut s = device(mock.port, "123456")
        .connect(Duration::from_secs(5))
        .await
        .unwrap();
    s.factory_reset().await.unwrap();
    s.close().await;
    // The list first, then the app's `MDCExecuteValueFactoryCommand` for the item named
    // "Factory Reset" (id 2), never anything else from the menu
    let sent: Vec<Vec<u8>> = mock.sent(cmd::TERMS);
    let mut execute = vec![sub::FACTORY_MENU];
    execute.extend_from_slice(b"2:2:2:0");
    let mut list = vec![sub::FACTORY_MENU];
    list.extend_from_slice(b"0:1:2:0");
    assert_eq!(sent, vec![list, execute]);
    // Large frame: AA D2 00 00 08 10 "2:2:2:0" cs
    assert!(mock.commands().iter().all(|(c, _)| *c == cmd::TERMS));
}
