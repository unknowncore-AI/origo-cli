def page(service, kind, query, values, positions, *, columns=("created_at", "id")):
    order = ",".join(columns)
    if positions is None:
        return service.store.all(f"{query} ORDER BY {order} LIMIT :limit", values)
    after, through = positions.get(kind, (None, None))
    if through is None:
        last = service.store.one(f"SELECT * FROM ({query}) pending ORDER BY "
                                 + ",".join(column + " DESC" for column in columns) + " LIMIT 1", values)
        if last is None:
            positions.pop(kind, None)
            return []
        through = tuple(last[column] for column in columns)
    selected = dict(values)
    boundary = " AND ".join(f"{column}<=:through{index}" for index, column in enumerate(columns))
    if len(columns) > 1:
        boundary = f"({order})<=(" + ",".join(f":through{index}" for index in range(len(columns))) + ")"
    selected.update({f"through{index}": value for index, value in enumerate(through)})
    if after is not None:
        names = ",".join(f":after{index}" for index in range(len(columns)))
        boundary += f" AND ({order})>({names})"
        selected.update({f"after{index}": value for index, value in enumerate(after)})
    rows = service.store.all(f"SELECT * FROM ({query}) pending WHERE {boundary} ORDER BY {order} LIMIT :limit", selected)
    end = tuple(rows[-1][column] for column in columns) if rows else None
    if len(rows) == values["limit"] and end != through:
        positions[kind] = (end, through)
    else:
        positions.pop(kind, None)
    return rows
