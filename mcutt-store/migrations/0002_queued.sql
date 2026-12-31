-- The PUBLISH never sent are not stored anymore, the kind 0 is not used.
UPDATE packets SET kind = 1
WHERE kind = 0;
