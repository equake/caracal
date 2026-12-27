use std::sync::Mutex;

use nvr_device::EventStream as _;
use tokio::time::timeout;

use super::*;

/// What the cloud answers, one after the other, and then the last one always.
#[derive(Default)]
struct Told {
    answers: VecDeque<Result<Vec<Event>, Error>>,
    last: Vec<Event>,
    days: Vec<NaiveDate>,
    renewed: Vec<Duration>,
}

#[derive(Default)]
struct Fake(Arc<Mutex<Told>>);

fn event(id: u32, kind: u32) -> Event {
    let at = NaiveDate::from_ymd_opt(2026, 1, 2).unwrap().and_hms_opt(3, 4, id);
    Event { id: id.to_string(), kind: Some(kind), at, time: String::new(), seen: None }
}

impl Source for Fake {
    fn events(
        &self,
        _: Camera,
        day: NaiveDate,
    ) -> impl Future<Output = Result<Vec<Event>, Error>> + Send + 'static {
        let mut told = self.0.lock().unwrap();
        told.days.push(day);
        let answer = match told.answers.pop_front() {
            Some(Ok(events)) => {
                told.last = events.clone();
                Ok(events)
            }
            Some(Err(e)) => Err(e),
            None => Ok(told.last.clone()),
        };
        async { answer }
    }

    async fn renew(&mut self, since: Instant) -> dev::Result<bool> {
        self.0.lock().unwrap().renewed.push(since.elapsed());
        Ok(since.elapsed() >= YIELD)
    }
}

async fn stream(answers: Vec<Result<Vec<Event>, Error>>) -> Stream<Fake> {
    let told = Told { answers: answers.into(), ..Default::default() };
    let source = Fake(Arc::new(Mutex::new(told)));
    Stream::open(source, vec![(dev::ChannelId(3), Camera::named("Door"))]).await.unwrap()
}

#[tokio::test(start_paused = true)]
async fn tells_only_what_is_new_and_in_order() {
    let start = Instant::now();
    let mut stream = stream(vec![
        Ok(vec![event(1, 2)]),
        Err(Error::Timeout("on purpose")),
        Ok(vec![event(3, 20), event(2, 1), event(1, 2)]),
    ])
    .await;
    for (second, kind) in [(2, dev::EventKind::Motion), (3, dev::EventKind::Person)] {
        for active in [true, false] {
            let event = stream.next().await.unwrap().unwrap();
            assert_eq!((event.channel, event.active), (Some(dev::ChannelId(3)), active));
            assert_eq!((event.at.unwrap().second, &event.kind), (second, &kind));
        }
    }
    assert_eq!(start.elapsed().as_secs(), 30);
    let more = timeout(Duration::from_secs(120), stream.next()).await;
    assert!(more.is_err(), "nothing else happened");
}

#[tokio::test(start_paused = true)]
async fn yields_the_account_to_who_took_it() {
    let mut stream = stream(vec![Ok(vec![]), Err(Error::Evicted), Ok(vec![event(1, 2)])]).await;
    let start = Instant::now();
    stream.next().await.unwrap().unwrap();
    assert!(start.elapsed() >= YIELD);
    assert_eq!(stream.source.0.lock().unwrap().renewed.len(), 20);
}

#[tokio::test(start_paused = true)]
async fn looks_at_the_day_before_after_midnight() {
    let mut stream = stream(vec![]).await;
    let day = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
    let next = day.succ_opt().unwrap();
    let mut days = async |at| {
        stream.source.0.lock().unwrap().days.clear();
        stream.look(at).await.unwrap();
        stream.source.0.lock().unwrap().days.clone()
    };
    assert_eq!(days(day.and_hms_opt(23, 59, 0).unwrap()).await, [day]);
    assert_eq!(days(next.and_hms_opt(0, 1, 0).unwrap()).await, [next, day]);
    assert_eq!(days(next.and_hms_opt(0, 11, 0).unwrap()).await, [next]);
}

#[tokio::test(start_paused = true)]
async fn asks_several_at_once() {
    let start = Instant::now();
    let slow = |n: u32| async move {
        sleep(Duration::from_secs(1)).await;
        Ok(n)
    };
    let mut all = together((0..6).map(slow)).await.unwrap();
    all.sort();
    assert_eq!(all, [0, 1, 2, 3, 4, 5]);
    assert_eq!(start.elapsed().as_secs(), 2, "four and then two");
    let one_fails = |n| async move { if n == 1 { Err(Error::Evicted) } else { slow(n).await } };
    assert!(matches!(together((0..3).map(one_fails)).await, Err(Error::Evicted)));
}

#[test]
fn tells_the_moments_of_a_time() {
    let at = |second| event(0, 2).at.unwrap().with_second(second).unwrap();
    let mut late = event(9, 2);
    late.at = None;
    let found = moments([event(5, 11), event(3, 2), event(1, 2), late].into_iter(), at(2), at(5));
    let told: Vec<_> = found.into_iter().map(|m| (m.at.second, m.kind)).collect();
    assert_eq!(told, [(3, dev::EventKind::Motion), (5, dev::EventKind::Person)]);
}

#[test]
fn names_the_kinds() {
    assert_eq!(kind(Some(21)), dev::EventKind::Storage);
    assert_eq!(kind(Some(99)), dev::EventKind::Other("Arenti 99".into()));
    assert_eq!(kind(Some(14)), dev::EventKind::Other("Dog bark".into()));
}
