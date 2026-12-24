import org.ankiquest.rules.ReviewWeighting
import org.ankiquest.rules.dayReviewXp
import org.ankiquest.rules.levelFor
import org.ankiquest.rules.reviewXp
import org.json.JSONObject
import java.io.File
import kotlin.math.abs

/** Test the generated Kotlin bindings with the same XP cases as Rust and Python. */
internal fun checkReviewXp(file: File) {
    val fixture = JSONObject(file.readText())
    val reviews = fixture.getJSONArray("reviews")
    val days = fixture.getJSONArray("days")
    val levels = fixture.getJSONArray("levels")
    check(reviews.length() > 0 && days.length() > 0 && levels.length() > 0)
    for (i in 0 until reviews.length()) {
        val row = reviews.getJSONObject(i)
        val xp =
            reviewXp(
                row.getInt("kind").toUByte(),
                row.getLong("last_ivl"),
                ReviewWeighting.valueOf(row.getString("weighting").uppercase()),
                row.getInt("prior").toUInt(),
                row.getLong("combo").toULong(),
            )
        check(abs(xp - row.getDouble("expected")) < 1e-9) { row.toString() }
    }
    for (i in 0 until days.length()) {
        val row = days.getJSONObject(i)
        val xp = dayReviewXp(row.getDouble("review_xp"), row.getLong("streak").toULong())
        check(xp == row.getLong("expected").toULong()) { row.toString() }
    }
    for (i in 0 until levels.length()) {
        val row = levels.getJSONObject(i)
        val result = levelFor(row.getLong("xp").toULong())
        check(result.level == row.getLong("level").toULong()) { row.toString() }
        check(result.xpIntoLevel == row.getLong("xp_into_level").toULong()) { row.toString() }
        check(result.xpForNext == row.getLong("xp_for_next").toULong()) { row.toString() }
    }
    println("${reviews.length() + days.length() + levels.length()} XP cases match")
}
