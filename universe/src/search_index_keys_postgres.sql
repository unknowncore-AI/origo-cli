CREATE OR REPLACE FUNCTION universe_search_index_keys(words TEXT[]) RETURNS TEXT[]
LANGUAGE SQL IMMUTABLE PARALLEL SAFE AS $function$
  SELECT COALESCE(array_agg(left(word,512)),ARRAY[]::TEXT[]) FROM unnest(words) AS word
$function$;

DROP INDEX IF EXISTS search_title_tokens;
DROP INDEX IF EXISTS search_body_tokens;
CREATE INDEX search_title_tokens ON search USING GIN(universe_search_index_keys(title_tokens));
CREATE INDEX search_body_tokens ON search USING GIN(universe_search_index_keys(body_tokens));
