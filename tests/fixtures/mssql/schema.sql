IF DB_ID(N'axion_dev') IS NULL
BEGIN
    CREATE DATABASE axion_dev;
END
GO

USE axion_dev;
GO

IF OBJECT_ID(N'dbo.categories', N'U') IS NULL
BEGIN
    CREATE TABLE dbo.categories (
        id INT IDENTITY(1,1) PRIMARY KEY,
        name NVARCHAR(80) NOT NULL UNIQUE
    );
    INSERT INTO dbo.categories (name) VALUES (N'Hardware'), (N'Software');
END
GO

IF OBJECT_ID(N'dbo.items', N'U') IS NULL
BEGIN
    CREATE TABLE dbo.items (
        id INT IDENTITY(1,1) PRIMARY KEY,
        category_id INT NOT NULL REFERENCES dbo.categories(id),
        name NVARCHAR(120) NOT NULL,
        price DECIMAL(10, 2) NOT NULL DEFAULT (0.00),
        active BIT NOT NULL DEFAULT (1),
        label AS (CONCAT(name, N' ($', CAST(price AS NVARCHAR(32)), N')'))
    );
    INSERT INTO dbo.items (category_id, name, price)
    VALUES (1, N'Mechanical Keyboard', 149.99), (2, N'Axion License', 0.00);
END
GO

IF OBJECT_ID(N'dbo.active_items', N'V') IS NULL
BEGIN
    EXEC(N'CREATE VIEW dbo.active_items AS SELECT id, name, price, label FROM dbo.items WHERE active = 1');
END
GO
