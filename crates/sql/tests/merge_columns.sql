CREATE FUNCTION merge_columns(before json, server json, device json) RETURNS json
LANGUAGE plpgsql IMMUTABLE AS $$
DECLARE
    c record;
    merged json := server;
BEGIN
    IF 'null'::json IN (before, server, device) THEN
        RAISE EXCEPTION 'the row was made or deleted on one side, written on the other'
            USING ERRCODE = '23N01';
    END IF;
    FOR c IN SELECT key, value FROM json_each(device) LOOP
        IF c.value IS DISTINCT FROM before -> c.key THEN             -- the device changed it
            IF server -> c.key IS DISTINCT FROM before -> c.key      -- and so did another,
               AND server -> c.key IS DISTINCT FROM c.value THEN     -- to something else
                RAISE EXCEPTION 'both changed %', c.key USING ERRCODE = '23N01';
            END IF;
            merged := merged || json_build_object(c.key, c.value);
        END IF;
    END LOOP;
    RETURN merged;
END $$;
