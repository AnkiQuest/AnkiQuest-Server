import org.ankiquest.rules.HistoryDay
import org.ankiquest.rules.HistoryPhase
import org.ankiquest.rules.QuestFreezeDay
import org.ankiquest.rules.StreakBank
import org.ankiquest.rules.advanceHistoryDay
import org.ankiquest.rules.awardQuestFreeze
import org.json.JSONObject
import java.io.File

/** The same streak and freeze cases run through the generated bindings. */
internal fun checkHistoryStreak(file: File) {
    val fixture = JSONObject(file.readText())
    val days = fixture.getJSONArray("days")
    val quests = fixture.getJSONArray("quests")
    check(days.length() > 0 && quests.length() > 0)
    for (i in 0 until days.length()) {
        val row = days.getJSONObject(i)
        val bank = row.getJSONObject("bank")
        val day = row.getJSONObject("day")
        val next =
            advanceHistoryDay(
                StreakBank(bank.getLong("streak").toULong(), bank.getInt("freezes").toUInt()),
                HistoryDay(
                    HistoryPhase.valueOf(day.getString("phase").uppercase()),
                    day.getBoolean("counts"),
                    day.getBoolean("ended"),
                    day.getBoolean("clock_skipped"),
                    day.getBoolean("rest_day"),
                    day.getBoolean("protection"),
                ),
            )
        val expected = row.getJSONObject("expected")
        val expectedBank = expected.getJSONObject("bank")
        check(next.bank.streak == expectedBank.getLong("streak").toULong()) { row.toString() }
        check(next.bank.freezes == expectedBank.getInt("freezes").toUInt()) { row.toString() }
        check(next.coverage.name.lowercase() == expected.getString("coverage")) { row.toString() }
    }
    for (i in 0 until quests.length()) {
        val row = quests.getJSONObject(i)
        val day = row.getJSONObject("day")
        val award =
            awardQuestFreeze(
                row.getInt("freezes").toUInt(),
                QuestFreezeDay(
                    HistoryPhase.valueOf(day.getString("phase").uppercase()),
                    day.getBoolean("protection"),
                    day.getBoolean("completed"),
                ),
            )
        val expected = row.getJSONObject("expected")
        check(award.freezes == expected.getInt("freezes").toUInt()) { row.toString() }
        check(award.earned == expected.getBoolean("earned")) { row.toString() }
    }
    println("${days.length() + quests.length()} historical streak cases match")
}
