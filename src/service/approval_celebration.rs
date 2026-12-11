//! The message an uploader gets when their song is first published. It is sent once per song,
//! so it celebrates instead of reporting: one of several templates, picked per review.
//!
//! The copy praises the work. It never frames the moment as reviewers granting or ruling on
//! anything, since the reviewers are the community itself.

/// Title and body of the approval message, shared by the in-app notification and the email.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Celebration {
    pub title: String,
    pub body: String,
}

/// `{song}` is the title in 《》, `{jmid}` the song's display ID.
const TEMPLATES: &[(&str, &str)] = &[
    (
        "喜报",
        "热烈祝贺{song}正式登陆基米天堂！全体基米奔走相告，曲库蓬荜生辉。编号 {jmid}，天堂从此又多了一件绝世珍品。",
    ),
    (
        "你的第一批听众已就位",
        "先赤委员有幸成为{song}的第一批听众，听完久久不能平静。现在它正式上线了，编号 {jmid}。接下来，轮到全天堂的基米了。",
    ),
    (
        "入藏证书",
        "兹收到{song}一件，品相绝佳、声色俱佳，现正式收入基米天堂永久馆藏，馆藏编号 {jmid}。特发此证。",
    ),
    (
        "贺电",
        "值此{song}正式登陆基米天堂之际，全体基米谨致以最热烈的祝贺！编号 {jmid}，愿它常驻歌单，循环不息。\n\n此致\n敬礼",
    ),
    (
        "捷报",
        "前方传来捷报：{song}已于今日成功登陆基米天堂，编号 {jmid}。后方基米听闻，无不欢呼雀跃。",
    ),
    (
        "出生证明",
        "姓名{song}，出生地基米天堂，编号 {jmid}。出生时声音嘹亮，旋律健康。作者与作品均平安。",
    ),
    (
        "你的作品已签收",
        "{song}已由基米天堂签收，运单号 {jmid}，签收人：全体基米。包装完好，内容物为绝世珍品一件。",
    ),
    (
        "天堂天气预报",
        "今日基米天堂晴，全域有{song}，编号 {jmid}。预计将持续单曲循环，请各位基米做好耳朵怀孕的准备。",
    ),
];

/// The celebration for a review. The template is chosen from the review ID, so the notification
/// and the email of one approval always match, while consecutive reviews look random.
pub fn for_review(review_id: i64, song_title: &str, song_display_id: &str) -> Celebration {
    let (title, body) = TEMPLATES[(mix(review_id as u64) % TEMPLATES.len() as u64) as usize];
    Celebration {
        title: title.to_string(),
        body: body
            .replace("{song}", &format!("《{song_title}》"))
            .replace("{jmid}", song_display_id),
    }
}

/// SplitMix64 finalizer: spreads sequential IDs evenly over the templates.
fn mix(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn every_template_names_the_song_and_its_id() {
        for (title, body) in TEMPLATES {
            assert!(!title.is_empty());
            assert_eq!(body.matches("{song}").count(), 1, "{title}");
            assert_eq!(body.matches("{jmid}").count(), 1, "{title}");
        }
    }

    #[test]
    fn same_review_same_message() {
        assert_eq!(for_review(42, "哈基米", "JM-ABC-123"), for_review(42, "哈基米", "JM-ABC-123"));
        let c = for_review(42, "哈基米", "JM-ABC-123");
        assert!(c.body.contains("《哈基米》") && c.body.contains("JM-ABC-123") && !c.body.contains('{'));
    }

    #[test]
    fn sequential_reviews_reach_every_template() {
        let titles: HashSet<String> = (1..200).map(|id| for_review(id, "x", "JM-ABC-123").title).collect();
        assert_eq!(titles.len(), TEMPLATES.len());
    }
}
