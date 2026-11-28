//! Manual smoke test:
//!   FLUXER_TOKEN=flx_... cargo run -p fluxer-api --example smoke [GUILD_ID CHANNEL_ID]
//! Prints guilds and voice channels; with IDs, joins that channel and prints the VoiceServer.

use std::time::Duration;

use fluxer_api::{Event, Gateway};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let token = std::env::var("FLUXER_TOKEN").map_err(|_| anyhow::anyhow!("set FLUXER_TOKEN"))?;
    let args: Vec<String> = std::env::args().skip(1).collect();

    let inst = fluxer_api::discover("https://fluxer.com").await?;
    let (gw, mut events) = Gateway::connect(&inst, &token).await?;
    // Give lazy GUILD_CREATEs a moment.
    tokio::time::sleep(Duration::from_secs(2)).await;

    let snap = gw.state();
    if let Some(u) = &snap.user {
        println!("logged in as {} ({}) id {}", u.display_name, u.username, u.id);
    }
    for g in &snap.guilds {
        println!("guild {} {}{}", g.id, g.name, if g.unavailable { " (unavailable)" } else { "" });
        for c in &g.voice_channels {
            println!("  voice {} {}{}", c.id, c.name, if c.rtc_p2p { " [p2p]" } else { "" });
            for m in &c.members {
                println!("    {} conn={} streaming={} key={:?}", m.display_name, m.connection_id, m.self_stream, m.stream_key);
            }
        }
    }

    let [guild, channel] = args.as_slice() else { return Ok(()) };
    gw.join_voice(guild, channel);
    let deadline = tokio::time::sleep(Duration::from_secs(15));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => { println!("timed out waiting for VoiceServer"); break }
            ev = events.recv() => match ev {
                Some(Event::VoiceServer(vs)) => { println!("{vs:#?}"); break }
                Some(Event::VoiceError(e)) => { println!("voice error: {e}"); break }
                Some(Event::Disconnected(e)) => { println!("disconnected: {e}"); return Ok(()) }
                Some(other) => println!("event: {other:?}"),
                None => return Ok(()),
            }
        }
    }
    println!("own voice: {:?}", gw.state().voice);
    gw.leave_voice();
    tokio::time::sleep(Duration::from_secs(1)).await;
    Ok(())
}
