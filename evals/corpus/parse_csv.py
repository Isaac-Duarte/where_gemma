import csv

def column_total(path, column):
    with open(path, newline='') as f:
        return sum(float(row[column]) for row in csv.DictReader(f))
