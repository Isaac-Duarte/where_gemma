def slugify(s):
    return '-'.join(w.lower() for w in s.split() if w.isalnum())
