//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 31, 2026
//!
//! Functionality:
//! - A library whose public functions name a channel, an array of channels or a
//!   session endpoint loads and runs, and its modules can call one another with
//!   them.

use codira_test::CompileAndRunTestDriver;

#[test]
fn public_functions_may_take_channels_and_sessions() {
    let driver = CompileAndRunTestDriver::from_fixture(
        r#"
    //- /codira.toml
    [package]
    name="handles"
    version="0.0.0"

    //- /src/mod.code
    import peer.{Ping, answer, fill, first}

    public func through_another_module() -> i64 {
        scope {
            let one = channel(1);
            let many = channels(3, 1);
            fill(one, 40);
            fill(many[2], 2);
            let (me, them) = Ping.open();
            spawn serve(them);
            me <- 100;
            first(one) + first(many[2]) + <-me
        }
    }

    func serve(ep: dual Ping) {
        answer(ep)
    }

    public func count(all: Channels[String]) -> usize {
        all.len()
    }

    //- /src/peer.code
    public session Ping {
        send i64
        recv i64
    }

    public func fill(c: Channel[i64], value: i64) {
        c <- value
    }

    public func first(c: Channel[i64]) -> i64 {
        <-c
    }

    public func answer(ep: dual Ping) {
        let n = <-ep;
        ep <- n + 1
    }
    "#,
        |builder| builder,
    )
    .expect("the library loads");

    let total: i64 = driver.runtime.invoke("through_another_module", ()).unwrap();
    assert_eq!(total, 143);

    // The host has no way to make a channel, so it cannot call these.
    let refused = driver.runtime.invoke::<usize, _>("count", (3usize,));
    assert!(refused.is_err(), "a number is not an array of channels");
}
