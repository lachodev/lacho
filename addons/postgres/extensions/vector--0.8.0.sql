-- Lacho / Electric WASI PGlite: pgvector without MODULE_PATHNAME.
-- Storage is text; signup/login never query embeddings.
CREATE TYPE vector;

CREATE FUNCTION vector_in(cstring) RETURNS vector
    LANGUAGE internal IMMUTABLE STRICT PARALLEL SAFE
    AS 'textin';

CREATE FUNCTION vector_out(vector) RETURNS cstring
    LANGUAGE internal IMMUTABLE STRICT PARALLEL SAFE
    AS 'textout';

CREATE FUNCTION vector_typmod_in(cstring[]) RETURNS integer
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    AS $$ SELECT COALESCE(NULLIF($1[1]::text, '')::integer, -1) $$;

CREATE TYPE vector (
    INTERNALLENGTH = VARIABLE,
    INPUT = vector_in,
    OUTPUT = vector_out,
    TYPMOD_IN = vector_typmod_in,
    STORAGE = extended
);
