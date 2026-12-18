-- Lossless simple-dictionary token order for positional phrase checks. TSVECTOR
-- retains at most 256 positions per lexeme, with a largest position of 16383.
-- Token order is generated on index writes; searches check only GIN candidates.
CREATE OR REPLACE FUNCTION universe_search_tokens(value TEXT) RETURNS TEXT[]
LANGUAGE SQL IMMUTABLE PARALLEL SAFE AS $function$
  SELECT COALESCE(array_agg(term.lexeme ORDER BY parsed.ordinal, term.ordinal), ARRAY[]::TEXT[])
  FROM ts_debug('simple'::regconfig, value) WITH ORDINALITY
    AS parsed(alias, description, token, dictionaries, dictionary, lexemes, ordinal)
  CROSS JOIN LATERAL unnest(parsed.lexemes) WITH ORDINALITY AS term(lexeme, ordinal)
$function$;

ALTER TABLE search ADD COLUMN IF NOT EXISTS title_tokens TEXT[]
  GENERATED ALWAYS AS (universe_search_tokens(title)) STORED;
ALTER TABLE search ADD COLUMN IF NOT EXISTS body_tokens TEXT[]
  GENERATED ALWAYS AS (universe_search_tokens(body)) STORED;

CREATE OR REPLACE FUNCTION universe_search_terms(parts JSONB) RETURNS TSQUERY
LANGUAGE SQL IMMUTABLE PARALLEL SAFE AS $function$
  SELECT COALESCE(string_agg(quote_literal(term) ||
    CASE WHEN (part->>'prefix')::BOOLEAN THEN ':*' ELSE '' END, ' & '), '')::TSQUERY
  FROM jsonb_array_elements(parts) AS part
  CROSS JOIN LATERAL unnest(tsvector_to_array(to_tsvector('simple'::regconfig, part->>'text'))) AS term
$function$;
