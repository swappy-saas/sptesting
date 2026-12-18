CREATE TABLE public.libraries (
    id serial PRIMARY KEY,
    name text NOT NULL
);

CREATE TABLE public.members (
    id serial PRIMARY KEY,
    library_id integer NOT NULL REFERENCES public.libraries(id),
    first_name text NOT NULL
);
