// SPDX-License-Identifier: AGPL-3.0-or-later
// Proposed #273 acceptance cases. Synthetic, in-memory SQL only. This does
// not exercise the server. Replace the model with the real store before merge.
import assert from "node:assert/strict";
import {DatabaseSync} from "node:sqlite";
import {test} from "node:test";

const day = 86_400_000;
const submitted = 1_800_000_000_123;
const submit = `insert into reports values
    ('receipt-1','reporter','target','item-1','reason-1','synthetic item',?,null)
    on conflict(reporter,source) do nothing`;
const purge = `delete from reports where submitted <= ? - 90 * 86400000
    or first_resolved <= ? - 30 * 86400000`;
const resolve = "update reports set first_resolved=coalesce(first_resolved,?) where receipt='receipt-1'";
const withdraw = "delete from reports where reporter=? and receipt='receipt-1'";
const receipts = "select receipt,submitted from reports where reporter=?";
const active = `select source,reason,evidence from reports
    where submitted > ? - 90 * 86400000
    and (first_resolved is null or first_resolved > ? - 30 * 86400000)`;

function scenario(name: string, run: (db: DatabaseSync) => void) {
    test(name, () => {
        const db = new DatabaseSync(":memory:");
        try {
            db.exec(`
                pragma foreign_keys=on;
                create table accounts (id text primary key);
                insert into accounts values ('reporter'), ('target'), ('other');
                create table reports (
                    receipt text primary key,
                    reporter text not null references accounts(id) on update cascade on delete cascade,
                    target text not null references accounts(id) on update cascade on delete cascade,
                    source text not null, reason text not null, evidence text not null,
                    submitted integer not null, first_resolved integer,
                    unique(reporter,source)
                ) strict;
            `);
            db.prepare(submit).run(submitted);
            run(db);
        } finally {
            db.close();
        }
    });
}

function remaining(db: DatabaseSync) {
    return db.prepare("select * from reports").all().length;
}

for (const [name, resolved, expiry] of [
    ["unresolved", null, 90],
    ["early resolution", 5, 35],
    ["equal deadlines", 60, 90],
    ["late resolution", 89, 90],
] as const) {
    scenario(name + " expires at the earlier deadline, including the boundary", db => {
        if (resolved !== null) db.prepare(resolve).run(submitted + resolved * day);
        const deadline = submitted + expiry * day;
        assert.equal(db.prepare(purge).run(deadline - 1, deadline - 1).changes, 0);
        assert.equal(remaining(db), 1);
        // If cleanup is late, the operator should still lose access on time.
        const queue = db.prepare(active);
        assert.equal(queue.all(deadline - 1, deadline - 1).length, 1);
        assert.deepEqual(queue.all(deadline, deadline), []);
        assert.equal(db.prepare(purge).run(deadline, deadline).changes, 1);
        assert.equal(remaining(db), 0);
        assert.equal(db.prepare(purge).run(deadline, deadline).changes, 0);
    });
}

scenario("a retry and a second resolution cannot extend retention", db => {
    db.prepare(resolve).run(submitted + day);
    assert.equal(db.prepare(submit).run(submitted + 20 * day).changes, 0);
    db.prepare(resolve).run(submitted + 25 * day);
    const deadline = submitted + 31 * day;
    db.prepare(purge).run(deadline, deadline);
    assert.equal(remaining(db), 0);
});

for (const actor of ["reporter", "target"]) {
    scenario("deleting the renamed " + actor + " immediately removes all report data", db => {
        db.prepare("update accounts set id='renamed' where id=?").run(actor);
        assert.equal(remaining(db), 1);
        db.prepare("delete from accounts where id=?").run(actor);
        assert.equal(remaining(db), 1);
        db.prepare("delete from accounts where id='renamed'").run();
        assert.equal(remaining(db), 0);
        assert.equal(db.prepare("pragma foreign_key_check").all().length, 0);
    });
}

scenario("only the reporter can withdraw, including after resolution", db => {
    db.prepare(resolve).run(submitted + day);
    for (const actor of ["target", "other"]) {
        assert.equal(db.prepare(withdraw).run(actor).changes, 0);
    }
    assert.equal(db.prepare(withdraw).run("reporter").changes, 1);
    assert.equal(remaining(db), 0);
    assert.equal(db.prepare(withdraw).run("reporter").changes, 0);
});

scenario("receipt exports exclude evidence and cannot identify the reporter to others", db => {
    const read = db.prepare(receipts);
    assert.deepEqual(read.all("target"), []);
    assert.deepEqual(read.all("other"), []);
    const rows = read.all("reporter");
    assert.equal(rows.length, 1);
    assert.deepEqual({...rows[0]}, {receipt: "receipt-1", submitted});
    db.prepare("update accounts set id='renamed' where id='reporter'").run();
    assert.deepEqual(read.all("reporter"), []);
    assert.deepEqual(read.all("renamed"), rows);
    db.prepare("delete from accounts where id='other'").run();
    assert.equal(remaining(db), 1);
});

scenario("a retry cannot replace the original item or attach the surrounding thread", db => {
    const changed = submit.replace("receipt-1", "receipt-2").replace("synthetic item", "changed item");
    assert.equal(db.prepare(changed).run(submitted + day).changes, 0);
    const rows = db.prepare(active).all(submitted, submitted);
    assert.equal(rows.length, 1);
    assert.deepEqual({...rows[0]}, {source: "item-1", reason: "reason-1", evidence: "synthetic item"});
});
