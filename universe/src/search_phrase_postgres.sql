CREATE OR REPLACE FUNCTION universe_search_phrase(document TEXT[], parts JSONB) RETURNS BOOLEAN
LANGUAGE plpgsql IMMUTABLE PARALLEL SAFE AS $function$
DECLARE
  wanted TEXT[] := ARRAY[]::TEXT[];
  prefixes BOOLEAN[] := ARRAY[]::BOOLEAN[];
  part JSONB;
  words TEXT[];
  first_at INTEGER;
  offset_at INTEGER;
  width INTEGER;
  matched BOOLEAN;
BEGIN
  FOR part IN SELECT jsonb_array_elements(parts) LOOP
    words := universe_search_tokens(part->>'text');
    IF cardinality(words) > 0 THEN
      wanted := wanted || words;
      prefixes := prefixes || array_fill(FALSE, ARRAY[cardinality(words)]);
      prefixes[cardinality(prefixes)] := (part->>'prefix')::BOOLEAN;
    END IF;
  END LOOP;
  width := cardinality(wanted);
  IF width = 0 OR width > cardinality(document) THEN RETURN FALSE; END IF;
  FOR first_at IN
    SELECT ordinal FROM unnest(CASE WHEN prefixes[1] THEN
      ARRAY(SELECT ordinal::INTEGER FROM unnest(document) WITH ORDINALITY AS item(word, ordinal)
            WHERE starts_with(word, wanted[1]))
      ELSE array_positions(document, wanted[1]) END) AS item(ordinal)
    WHERE ordinal <= cardinality(document) - width + 1
  LOOP
    matched := TRUE;
    FOR offset_at IN 1..width LOOP
      IF NOT (CASE WHEN prefixes[offset_at]
        THEN starts_with(document[first_at + offset_at - 1], wanted[offset_at])
        ELSE document[first_at + offset_at - 1] = wanted[offset_at] END)
      THEN matched := FALSE; EXIT; END IF;
    END LOOP;
    IF matched THEN RETURN TRUE; END IF;
  END LOOP;
  RETURN FALSE;
END;
$function$;
