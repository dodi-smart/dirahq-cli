-- Every lineage pointer a decision declares, as JSON: [{"kind","to"}].
--
-- `supersedes` and `corrected_by` hold one id each, so a record corrected twice
-- kept only its last correction, and `superseded-by` / `amends` had nowhere to
-- go. The two columns stay: they are what older clouds read off the wire.
ALTER TABLE zavet_decisions ADD COLUMN links TEXT NOT NULL DEFAULT '[]';

UPDATE zavet_decisions
SET links = CASE
    WHEN supersedes IS NOT NULL AND corrected_by IS NOT NULL THEN
        json_array(json_object('kind', 'supersedes', 'to', supersedes),
                   json_object('kind', 'corrected-by', 'to', corrected_by))
    WHEN supersedes IS NOT NULL THEN
        json_array(json_object('kind', 'supersedes', 'to', supersedes))
    ELSE json_array(json_object('kind', 'corrected-by', 'to', corrected_by))
END
WHERE supersedes IS NOT NULL OR corrected_by IS NOT NULL;

-- Any row may be missing pointers its file does hold: the old parser dropped
-- lists, repeats and two of the four keys without a trace. An unknown hash reads
-- as "changed", so the next `dira zavet reindex` parses every record once more.
UPDATE zavet_decisions SET content_hash = NULL;
