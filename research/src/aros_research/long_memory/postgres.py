"""Derived PostgreSQL search; originals and current-source heads remain authoritative."""
from __future__ import annotations

import json
import re


def _grams(text):
    from .retrieval import CJK
    text = text.lower()
    grams = {text[index:index + 3] for index in range(len(text) - 2)}
    for part in re.findall(CJK + "+", text):
        grams.update(part[index:index + 2] for index in range(len(part) - 1))
    return sorted(grams)


def index_source(db, version_id, record):
    db.execute("""INSERT INTO long_memory_search(version_id,words,grams)
        VALUES(:version,to_tsvector('simple',:record),CAST(:grams AS TEXT[]))
        ON CONFLICT(version_id) DO UPDATE SET words=excluded.words,grams=excluded.grams""",
        {"version": version_id, "record": record, "grams": _grams(record)})


def rebuild_search(db):
    """Rebuild derived indexes inside the caller's explicit import transaction."""
    if db.dialect != "postgresql":
        raise ValueError("PostgreSQL search rebuild needs a PostgreSQL connection")
    db.execute("DELETE FROM long_memory_search")
    after = 0
    while True:
        rows = db.execute("""SELECT rowid,version_id,record FROM long_memory_raw
            WHERE rowid>:after ORDER BY rowid LIMIT 64""", {"after": after}).fetchall()
        if not rows:
            return
        for row in rows:
            index_source(db, row["version_id"], row["record"])
        after = rows[-1]["rowid"]


_HEADS = """FROM long_memory_search i JOIN long_memory_raw r USING(version_id)
    JOIN long_memory_sources s ON s.version_id=r.version_id AND s.session_id=r.session_id"""


def word_hits(db, session_id, query, limit, excluded):
    return db.execute(f"""SELECT r.ref,r.coverage,
        ts_headline('simple',r.record,q.query,
            'StartSel=[,StopSel=],MaxWords=32,MinWords=12,MaxFragments=1') AS excerpt,NULL AS pair
        {_HEADS} CROSS JOIN (SELECT websearch_to_tsquery('simple',:query) AS query) q
        WHERE i.words @@ q.query AND r.session_id=:session
            AND s.source_key NOT IN (SELECT jsonb_array_elements_text(CAST(:excluded AS JSONB)))
        ORDER BY ts_rank_cd(i.words,q.query) DESC,r.rowid LIMIT :limit""",
        {"session": session_id, "query": query, "limit": limit, "excluded": excluded}).fetchall()


def substring_hit_groups(db, session_id, groups, limit, excluded):
    from .retrieval import CJK

    results, terms, general = [[] for _ in groups], [], {}
    for index, group in enumerate(groups):
        if not all(re.fullmatch(CJK + "{2,3}", term) for term in group):
            general[index] = group
        for term in group:
            direct = bool(re.fullmatch(CJK + "{2,3}", term))
            indexed = [term] if direct else (_grams(term) or [term.lower()])
            terms.append({"term": term.lower(), "group_ordinal": index,
                          "position": len(terms), "grams": indexed, "direct": direct})
    if not terms:
        return results
    parameters = {"session": session_id, "terms": json.dumps(terms, ensure_ascii=False),
                  "general_groups": list(general), "limit": limit, "excluded": excluded}
    lookups = []
    if len(terms) <= 3:
        for index, term in enumerate(terms):
            parameters[f"grams{index}"] = term["grams"]
            parameters[f"term{index}"] = term["term"]
            exact = "" if term["direct"] else f" AND strpos(probe.text,:term{index})>0"
            lookups.append(f"(i.grams @> CAST(:grams{index} AS TEXT[]){exact})")
    source_text = ("CROSS JOIN LATERAL (SELECT lower(r.record) AS text OFFSET 0) probe"
                   if lookups and general else "")
    source_filter = "AND (" + " OR ".join(lookups) + ")" if lookups else ""
    rows = db.execute(f"""WITH terms AS MATERIALIZED (
        SELECT * FROM jsonb_to_recordset(CAST(:terms AS JSONB))
            AS t(term TEXT,group_ordinal INTEGER,position INTEGER,grams TEXT[],direct BOOLEAN)
        ), wanted AS MATERIALIZED (
            SELECT t.position,cardinality(t.grams) AS gram_count,unnest(t.grams) AS gram FROM terms t
        ), candidates AS MATERIALIZED (
            SELECT r.version_id,r.rowid,w.position
            {_HEADS}
            {source_text}
            CROSS JOIN LATERAL unnest(i.grams) g(gram)
            JOIN wanted w USING(gram)
            WHERE r.session_id=:session
                AND s.source_key NOT IN (SELECT jsonb_array_elements_text(CAST(:excluded AS JSONB)))
                {source_filter}
            GROUP BY r.version_id,r.rowid,w.position,w.gram_count
            HAVING COUNT(*)=w.gram_count
        ), documents AS (
            SELECT c.version_id,c.rowid,array_agg(c.position) AS positions,
                array_agg(DISTINCT t.group_ordinal) AS groups,
                bool_or(t.group_ordinal=ANY(CAST(:general_groups AS INTEGER[]))) AS needs_text
            FROM candidates c JOIN terms t USING(position) GROUP BY c.version_id,c.rowid
        ), matched AS (
            SELECT d.version_id,d.rowid,m.group_ordinal,m.score,m.first_position
            FROM documents d JOIN long_memory_raw r USING(version_id)
            CROSS JOIN LATERAL (
                SELECT CASE WHEN d.needs_text THEN lower(r.record) END AS text OFFSET 0
            ) n
            CROSS JOIN LATERAL (
                SELECT t.group_ordinal,COUNT(*) AS score,MIN(t.position) AS first_position
                FROM terms t LEFT JOIN unnest(d.positions) p(position) USING(position)
                WHERE t.group_ordinal=ANY(d.groups)
                    AND ((t.direct AND p.position IS NOT NULL) OR (NOT t.direct AND strpos(n.text,t.term)>0))
                GROUP BY t.group_ordinal HAVING bool_or(p.position IS NOT NULL)
            ) m
        ), ranked AS (
            SELECT *,ROW_NUMBER() OVER (PARTITION BY group_ordinal ORDER BY score DESC,rowid) AS ranking
            FROM matched
        ) SELECT r.version_id,r.ref,r.coverage,NULL AS excerpt,t.term AS pair,
            ranked.group_ordinal
        FROM ranked JOIN long_memory_raw r USING(version_id)
        JOIN terms t ON t.position=ranked.first_position
        WHERE ranked.ranking<=:limit ORDER BY ranked.group_ordinal,ranked.ranking""",
        parameters).fetchall()
    versions = sorted({row["version_id"] for row in rows if row["group_ordinal"] in general})
    records = {row["version_id"]: row["record"] for row in db.execute("""SELECT version_id,record
        FROM long_memory_raw WHERE version_id=ANY(CAST(:versions AS TEXT[]))""",
        {"versions": versions}).fetchall()} if versions else {}
    for row in rows:
        index = row["group_ordinal"]
        hit = {key: row[key] for key in ("ref", "coverage", "excerpt", "pair")}
        if index in general:
            text = records[row["version_id"]]
            match = next((match for term in general[index]
                          if (match := re.search(re.escape(term), text, re.IGNORECASE))), None)
            if match is None:
                continue
            hit["pair"] = match.group()
        results[index].append(hit)
    return results


def substring_hits(db, session_id, terms, limit, excluded):
    return substring_hit_groups(db, session_id, [terms], limit, excluded)[0]
