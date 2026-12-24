from shop import checkout, discount, total


def test_total():
    assert total([(4.5, 2), (1.0, 1)]) == 10.0


def test_checkout():
    assert checkout("ada@example.com", [(4.5, 2)]) == 9.0


def test_unknown_discount():
    assert discount("EXPIRED") == 0
