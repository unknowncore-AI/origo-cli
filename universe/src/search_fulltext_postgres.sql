-- These vectors preserve the historical score for ordinary bodies. Matching
-- uses the complete native lexeme arrays below: a large vector is never allowed
-- to reject publication or silently remove tail words from search candidates.
CREATE OR REPLACE FUNCTION universe_search_rank_text(value TEXT) RETURNS TEXT
LANGUAGE SQL IMMUTABLE PARALLEL SAFE AS $function$
  SELECT CASE WHEN octet_length(value) <= 262144 THEN value ELSE left(value,65536) END
$function$;

ALTER TABLE search DROP COLUMN document;
ALTER TABLE search ADD COLUMN document TSVECTOR GENERATED ALWAYS AS
  (to_tsvector('simple'::regconfig,universe_search_rank_text(universe_search_rank_text(title) || ' ' || universe_search_rank_text(body)))) STORED;
CREATE INDEX search_document ON search USING GIN(document);
ALTER TABLE search ADD COLUMN IF NOT EXISTS title_document TSVECTOR GENERATED ALWAYS AS
  (to_tsvector('simple'::regconfig,universe_search_rank_text(title))) STORED;
ALTER TABLE search ADD COLUMN IF NOT EXISTS body_document TSVECTOR GENERATED ALWAYS AS
  (to_tsvector('simple'::regconfig,universe_search_rank_text(body))) STORED;
-- Exact words are GIN candidates; the last word of a prefix component is left
-- to the retained lossless phrase matcher. No fixed token overlap is required.
CREATE OR REPLACE FUNCTION universe_search_required(parts JSONB) RETURNS TEXT[]
LANGUAGE SQL IMMUTABLE PARALLEL SAFE AS $function$
  SELECT COALESCE(array_agg(word),ARRAY[]::TEXT[])
  FROM jsonb_array_elements(parts) part
  CROSS JOIN LATERAL (SELECT universe_search_tokens(part->>'text') AS words) parsed
  CROSS JOIN LATERAL unnest(words) WITH ORDINALITY AS item(word,ordinal)
  WHERE NOT (part->>'prefix')::BOOLEAN OR ordinal < cardinality(words)
$function$;
