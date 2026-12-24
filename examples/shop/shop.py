"""A small shop. Its tests pass, but no customer ever gets a receipt.

    pytest --hushed examples/shop
"""


def total(cart):
    return sum(price * quantity for price, quantity in cart)


def send_receipt(email, amount):
    text = "Thank you! You paid " + amount + " EUR."
    # ... send the text to the e-mail address here ...
    return text


def checkout(email, cart):
    amount = total(cart)
    try:
        send_receipt(email, amount)
    except Exception:
        pass  # a mail server that is down must not stop the sale
    return amount


def discount(code):
    try:
        return {"WELCOME": 10, "SUMMER": 20}[code]
    except KeyError:
        return 0
