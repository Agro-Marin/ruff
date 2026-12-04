def three(orders, moves):  # E8546
    for order in orders:
        for line in order.order_line:
            for move in moves:
                if move.sale_line_id == line:
                    return move
    return None


def comprehension(rows, columns):  # E8546: the comprehension's two generators add up
    for row in rows:
        return [(cell, column) for cell in row for column in columns]
    return []


def two(rows):  # ok: rows by columns
    for row in rows:
        for cell in row:
            print(cell)


def nested_def(rows):  # ok: the inner def runs when called
    for row in rows:
        for cell in row:

            def show():
                for part in cell:
                    print(part)

            show()


def nested_lambda(rows):  # ok: the lambda runs when called
    for row in rows:
        for cell in row:
            cell.sort(key=lambda item: [part for part in item])


def while_loops(queue):  # E8546
    while queue:
        for item in queue.pop():
            while item:
                item -= 1
